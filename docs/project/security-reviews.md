# Security reviews

## Introduction

This page is the history of the package's security reviews: what each one looked at, what it found, and what was done about it. Every review had one question: **can one tenant read, write or affect another tenant's data, or can tenant-scoped code run with no tenant or the wrong one?**

Each finding came with a test that asserts the safe behaviour, so it failed until the finding was fixed. Nothing under `src/` was changed by a reviewer. Finding IDs (`R4-7`, `V7-1`) appear here, in the changelog and in [Known limits](/project/known-limits), where a limit a review found points back to its evidence.

## Which releases were reviewed {#which-releases-were-reviewed}

The package was reviewed three times before its first release, a fourth time before 0.1.0-beta.3, which added MySQL, SQLite and the tenant lifecycle (whose fixes were then verified), a fifth time before 0.1.0-beta.4 (whose fixes were also verified), a seventh time before 0.1.0-beta.7 (whose fixes were also verified), an eighth time before 0.2.0-beta.3, a ninth time before 0.2.0-beta.6, a tenth time before 0.5.0-beta.1 (whose fixes were also verified), an eleventh time before 0.7.0-beta.1, and a twelfth and thirteenth time before 0.7.0-beta.4, for the features still marked experimental for want of a review. Newest first:

**0.7.0-beta.4 was reviewed by REVIEW-12 and REVIEW-13**, before release, by a reviewer who didn't write the features. REVIEW-13 covered scheduled deletion and login handoff, which lose their Experimental label too: see [Thirteenth review](#thirteenth-review). REVIEW-12 covered resource syncing, row-level security, and what had changed in `tenants:restore` since the tenth review. The three lose their Experimental label on the strength of it: see [Twelfth review](#twelfth-review).

**0.5.0-beta.1 was reviewed by REVIEW-10**, before release, by a reviewer who didn't write the package. It covered everything that changed since 0.4.0-beta.2, on PostgreSQL, MySQL and SQLite: languages, writes repeated after a lost connection, and the AI SDK. It found eight problems, all new on the branch: three that let an AI stream's work act for the wrong tenant or for none, and one that could delete a database made in the meantime. All were fixed before release. A second pass over the fixes found nine more, six fixed and three documented. A third found that two of those fixes weren't safe, and older problems in removing, restoring and rotating at the same time, all fixed: see [Tenth review](#tenth-review), [Verification](#tenth-review-verification) and [Third pass](#tenth-review-third-pass).

**0.2.0-beta.6 was reviewed by REVIEW-9**, before release, by a reviewer who didn't write the package. It covered the tenant-aware workflow store, on PostgreSQL, MySQL and SQLite. It found no way for tenant code holding its scope to start, resume, read, cancel or block another tenant's run. Its findings were fixed or documented before release, in one fix round with no second review, so each fix was shown to matter by its test: see [Ninth review](#ninth-review).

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
| [REVIEW-9.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-9.md) | 5th December 2026, PR #24 at `d951d0b`, `laravel-rust` 0.2.0 | A reviewer who did not write the package; scope: the tenant-aware workflows of 0.2.0-beta.6 | [`tests/review9.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review9.rs) |
| [REVIEW-4-VERIFY.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-4-VERIFY.md) | 2nd December 2026, branch `beta-3` at `5f89263`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: the fixes for REVIEW-4 | [`tests/review4_verify.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4_verify.rs) |

The seventh, eighth and tenth reviews have no report file. The tenth's tests are in [`tests/review10_ai.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review10_ai.rs), [`tests/review10_locks.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review10_locks.rs) and [`tests/review10_lifecycle.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review10_lifecycle.rs). The seventh's and eighth's are in [`tests/review7.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7.rs), [`tests/review7_verify.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7_verify.rs), [`tests/review7_followups.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review7_followups.rs) and [`tests/review8.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review8.rs); all their findings are summarised [below](#seventh-review).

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

## Ninth review

Seven findings (R9-1 to R9-7) in 0.2.0-beta.6's tenant-aware workflows, reviewed on PR #24 at `d951d0b`: no high, three medium and four low. None was a regression from 0.2.0-beta.5; each was a place where the old behaviour survived. Four were fixed (R9-2 by R9-1's fix) and three documented, before release, in one fix round with no second review. So each fix was shown to matter: its test passes on PostgreSQL, MySQL and SQLite, and fails again with the fix taken out. Its tests are in [`tests/review9.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review9.rs), and the fixes' own in `tests/workflows.rs`.

| Finding | Severity | Status in 0.2.0-beta.6 |
|---|---|---|
| **R9-1** (single-database mode): a start or resume that lost its tenant scope was filed as central once the `tenant` log label was gone (a tenant scope inside a central transaction, another tenant's scope ending first, a task outliving its scope), and two tenants met in the central segment | Medium | **Fixed.** The store never treats a missing scope as central, in either mode: a start, resume, `find`, `cancel`, `waiting_for` or listing with neither a tenant scope nor `tenancy::central` fails with `WorkflowWithoutScope`. The label only picks the message. Only the framework's `workflow:*` commands' lookups, and the advance's lookup of a run the store has just held, are let through. Central workflow code must now say it's central: see the CHANGELOG. Tests: `r9_1_a`, `r9_1_b`, `r9_1_c`, and `a_missing_scope_is_never_central` in both modes |
| **R9-2**: a tenant's link built with the framework's helper, which is every link sent before the upgrade, resumed a central run waiting on the same token | Medium | **Fixed by R9-1's fix.** A request to `/_workflow/resume` has no scope, so the store resumes nothing and the route answers `404`, for every link built with the framework's helpers. Central runs' links go through the new `workflows::central_routes`, behind `EnsureCentral`. Test: `r9_2_a` (it fails with the fix taken out: with the strict scope rule alone the route answers `500`; with neither, the central run is resumed) |
| **R9-3** (PostgreSQL, MySQL): a failed attribute write (a value over 255 characters, or `Tenant` colliding with `tenant` under MySQL's collation) left a tenant's run with no segment: outside maintenance and deprovisioning, sharing unprefixed tokens | Medium | **Fixed.** The run's segment is written into its own row, as a hidden context value, in the statement that creates it; visibility, the maintenance hold and deletion read it there. Attributes named `tenant` or `tenancy.segment` in any letter case, and names or values over 255 characters, are refused before anything is written. Tests: `r9_3_a`, `r9_3_b`, `attributes_that_would_collide_or_overflow_are_refused`, `a_run_keeps_its_tenant_when_its_attributes_are_lost` |
| **R9-4**: where the scope was lost, `find` and `cancel` acted as central: an unwrapped step found and cancelled another tenant's run | Low | **Fixed** with R9-1: lookups refuse a missing scope as starts and resumes do. Test: `r9_4` |
| R9-5: a tenant's resume reaches a run from before the store whose token happens to read `tenant:{key}:…` | Low | **Documented** in [Known limits](/project/known-limits); its test stays ignored. R9-3's fix means new runs no longer lose their segment, so this concerns only runs from before the upgrade |
| R9-6 (database per tenant): maintenance is checked when a run is claimed, not before each step | Low | **Documented** in [Known limits](/project/known-limits) and [Workflows](/features/workflows#maintenance-deprovisioning-and-deletion); its test stays ignored |
| R9-7 (single-database mode): a waiting run outlives its tenant, and a new tenant with the same key inherits it | Low | **Documented** in [Known limits](/project/known-limits); its test stays ignored. `tenants:delete-due` already deletes a tenant's runs in single-database mode (`scheduled_deletion_cancels_and_deletes_the_tenants_runs`). Making `Tenants::deprovision` work in single-database mode would change what it promises (a refusal before anything is touched, a report of a dropped database), so it wasn't done in this round |

The review's nine false or overstated claims were corrected in the CHANGELOG, UPGRADE.md, the Workflows page, Known limits and the module's rustdoc: what a lost or missing scope does, the framework route's `404`, the run's attributes, runs from before the store, maintenance and deletion (which also need `Tenants` registered as a service), and `workflow::retry`, which the framework doesn't have (the `workflow:retry` command uses the store's retry). The review's notes are on the Workflows page too: a finder that hides suspended tenants gets their runs cancelled, `as_tenant` trusts the input's `JobTenant`, and the segment prefix shortens the room left for tokens and unique keys.

## Tenth review

Eight findings (R10-1 to R10-8) on 0.5.0-beta.1's branch at `25a5d93`: one high, three medium and four low. None was in an earlier release. Each came with a test that failed on every driver it applies to, and passes with its fix.

| Finding | Severity | Status in 0.5.0-beta.1 |
|---|---|---|
| **R10-1** (PostgreSQL, MySQL): a `DROP DATABASE` whose reply was lost was sent again, and deleted the database another process had made for the tenant since | High | **Fixed.** It's sent once. After a lost connection the package looks whether the database is gone, and fails if one is there. Tests: `a_repeated_drop_leaves_a_database_made_since`, `a_repeated_drop_on_its_own_leaves_a_database_made_since`, `a_drop_that_never_ran_fails_and_can_be_run_again` |
| **R10-2**: a plain job or queued listener that a streamed AI tool ran inline had no tenant. In single-database mode its unchecked writes reached every tenant's rows | Medium | **Fixed.** The stream's own task is known, so such work is refused or guarded as in any tenant scope. What the agent's `messages` runs inline, before the reply starts, is [documented](/features/ai#limits). Tests: `a_job_run_inline_by_a_streamed_tool_is_still_guarded`, `a_queued_listener_run_inline_by_a_streamed_tool_is_still_guarded`, `known_limit_a_plain_job_run_inline_by_messages_has_no_tenant` |
| **R10-3**: a plain task or stream started while a streamed tool worked as another tenant, or as central code, ran as the stream's tenant | Medium | **Fixed.** Entering a scope takes the stream's mark away. Tests: `a_task_started_as_another_tenant_isnt_the_streams_tenant`, `an_inner_stream_started_as_another_tenant_isnt_the_outer_streams_tenant`, `a_task_started_centrally_isnt_the_streams_tenant` |
| **R10-4** (single-database mode): the write guard took a task that outlived its stream for central code | Medium | **Fixed.** Its unchecked writes to tenant tables fail with `NoTenant`. Test: `a_task_that_outlives_its_stream_cant_write_every_tenants_rows` |
| R10-5 (PostgreSQL, MySQL): `increment` could take another process's count for its own, and lose one | Low | Fixed: when the commit's reply is lost, it returns the error. Test: `a_count_rolled_back_isnt_taken_for_another_processs` |
| R10-6 (PostgreSQL, MySQL): with `time_precision` 0, `add` could tell two callers they had added the value | Low | Fixed: the same, below 6 digits. Test: `an_added_value_has_one_winner_with_whole_second_expirations` |
| R10-7 (PostgreSQL, MySQL): a short lock could be reported as acquired after it had expired, when reconnecting took longer than it lasts | Low | Fixed: the time counts from when each try is connected. Test: `a_lock_acquired_after_a_slow_reconnect_is_held` |
| R10-8 (PostgreSQL, MySQL): an error after a lost `CREATE DATABASE` named a command that can't continue it | Low | Fixed: it says how to recover by hand, as in [Known limits](/project/known-limits). Test: `a_lost_create_can_be_recovered_as_its_error_says` |

Two of its remarks were fixed too, both for MySQL: after a lost connection the migration lock waited its whole timeout again, and the central lock waited MySQL's own 50 seconds. Tests: `a_migration_lock_still_times_out_after_its_session_is_lost`, `a_central_lock_still_times_out_after_its_session_is_lost`. Fixing R10-7 turned up one more case, a commit that arrives after the store has looked for it: `a_lock_or_value_committed_late_is_still_ours`.

## Verification of the tenth review's fixes {#tenth-review-verification}

The same reviewer then attacked the fixes. The write guard (R10-4) held against nine raw writes from a task that had outlived its stream, and so did the locks (R10-7) and both lock waits. It found nine more problems: some in the fixes, some beside them. Six are fixed and three are limits the package can't close.

| Finding | Severity | Status in 0.5.0-beta.1 |
|---|---|---|
| **V10-1**: in a stream, a plain job run inline by an `on_start` hook the application added has no tenant, as in `messages`. In single-database mode its unchecked writes reach every tenant's rows | Medium | **Documented** in [AI SDK](/features/ai#limits): the framework offers no earlier hook, and an inline job's context is always fresh. `TenantAware` carries the tenant. Test: `known_limit_a_plain_job_run_inline_by_an_on_start_hook_has_no_tenant` |
| **V10-2**: the same for one run by a `laravel::task::spawn` in a tool, while the reply is written or after | Medium | **Documented**, with V10-1. It's so without a stream too: use `tenancy::spawn`. Tests: `known_limit_a_plain_job_run_inline_by_a_plain_task_has_no_tenant`, `known_limit_a_plain_job_run_inline_by_a_task_that_outlives_its_stream_has_no_tenant` |
| V10-3 (PostgreSQL, MySQL): after a lost drop, `tenants:migrate-fresh` couldn't be run again | Low | Fixed: it takes up a database marked `dropping`, and the tenant stays down. Test: `a_fresh_whose_drop_never_ran_can_be_run_again` |
| V10-4 (PostgreSQL, MySQL): when the server runs that drop late, the next run can't know the tenant was down | Low | **Documented**: the state is in the database, so the error says to run `tenants:down` again. Test: `known_limit_a_fresh_whose_drop_ran_late_forgets_the_maintenance` |
| V10-5 (PostgreSQL): a pending database whose drop was lost while it was discarded lost its row as well, so no command could remove it | Low | Fixed: the row goes only with the database. Test: `a_pending_database_whose_drop_is_lost_can_be_cleared` |
| V10-6 (PostgreSQL, MySQL): a restore whose drop never ran said the tenant's database had been dropped | Low | Fixed. Test: `a_restore_whose_drop_never_ran_says_what_is_there` |
| V10-7 (PostgreSQL, MySQL): after a late or lost commit, `add` could say someone else had added the value, or have two winners for a value kept for ever, and a lock in a whole-second column could be reported as someone else's | Low | Fixed: it returns the lost connection's error when it can't tell. Tests: `a_value_added_late_with_whole_seconds_isnt_reported_as_someone_elses`, `a_value_added_for_ever_has_one_winner`, `a_lock_in_a_whole_second_column_is_ours_after_a_lost_commit` |
| V10-8 (MySQL): a rotation that lost two connections locked the tenant's account | Low | Fixed: the stored password is restored in two tries before the account is locked. Test: `a_rotation_that_loses_two_connections_leaves_the_tenant_served` |
| V10-9 (MySQL): a trigger made again with the tenant's own account could be dropped without its table locked, so rows written then missed it | Low | Fixed: the lock, the drop and the creation stay on one connection, or all start again. Test: `a_trigger_made_again_keeps_its_table_locked` |

A third pass checked these fixes: see below.

## Third pass over the tenth review {#tenth-review-third-pass}

The same reviewer took the six fixes of the second pass one at a time: ran each test with only that fix taken out, lost connections before, during and after each statement, and ran two processes against each other. Every test failed without its fix. Four fixes held, and two didn't.

| Fix | Verdict |
|---|---|
| V10-3, `tenants:migrate-fresh` again after a lost drop | **Broken**: it opened a way to lose the tenant's new database (V10-10) |
| V10-5, a pending database keeps its row | Holds |
| V10-6, what a restore says after a failed drop | Holds. Two restores at once lost data beside it (V10-11) |
| V10-7, `add` and a lock when they can't tell | Holds |
| V10-8, a MySQL rotation that loses two connections | **Broken** once the tenant's lock was lost too (V10-12) |
| V10-9, a trigger made again under a held lock | Holds as documented, with one limit (V10-15) |

| Finding | Severity | Status in 0.5.0-beta.1 |
|---|---|---|
| **V10-10** (PostgreSQL, MySQL): a second `tenants:migrate-fresh` could finish the first one's drop and make the database anew, and the first one's `DROP DATABASE` then deleted it. So could `tenants:drop-database` and `tenants:create-database` beside an older `tenants:migrate-fresh`, which V10-3 hadn't introduced | High | **Fixed** by [the drop lock](/database/creating-and-removing-tenants#the-drop-lock), held by the session that sends the drop, so one that arrives late can't take a newer database either. Tests: `a_second_fresh_isnt_undone_by_the_firsts_drop`, `a_database_made_after_a_drop_isnt_dropped_by_an_older_fresh`, `a_drop_that_arrives_late_doesnt_take_the_next_database`, and `…_with_mysql_users` and `…_with_postgres_roles` |
| **V10-11**: two commands that drop one tenant's database, such as two restores, could each check it and then drop what the other had made since. In earlier releases too | High | **Fixed** by the same lock, which a restore holds from start to end. Tests: `a_restore_doesnt_drop_what_another_command_made`, `a_drop_doesnt_take_a_database_made_after_its_check` |
| **V10-12** (PostgreSQL and MySQL, with an account per tenant): a rotation that had lost the tenant's lock put the old password back over one another process had stored since, and the tenant couldn't log in until `--rotate --repair` | Medium | **Fixed**: the lock and the stored password are checked before a password is set, stored or put back. Tests: `a_mysql_rotation_that_lost_its_lock_leaves_the_next_ones_password`, `a_postgres_rotation_that_lost_its_lock_leaves_the_next_ones_password` |
| V10-13 (MySQL with a user per tenant): one tenant's held lock could hold up another tenant's first one. In earlier releases too | Low | Fixed: a lock's row is made before it's locked. Test: `a_held_lock_doesnt_hold_up_another_tenants_first` |
| V10-14 (PostgreSQL with a role per tenant): after a lost reply to the commit that makes a tenant's roles, the error said none was made. After one to the statement that stores a rotated password, on both servers, a rotation could reset a password that had been stored | Low | Fixed: the package looks again before it says or resets anything. Tests: the `…_with_postgres_roles_survives_every_lost_reply` tests, `a_postgres_rotation_stored_unseen_leaves_the_tenant_served` and `a_mysql_rotation_stored_unseen_leaves_the_tenant_served` |
| V10-15 (MySQL): a trigger whose connection is lost between its drop and its creation misses rows written then. If it couldn't be made again, the error didn't say so | Low | The error names it and gives its statement. The gap was documented, and is closed since: rows are [refused](/database/mysql#how-definers-are-changed) until the trigger is back. Tests: `a_trigger_that_couldnt_be_made_again_keeps_rows_out_until_it_is`, `a_row_never_misses_a_trigger_whose_connection_is_lost` |

It also corrected two messages: a restore whose drop failed didn't name the copy it left (`a_restore_whose_drop_failed_names_the_copy_it_leaves`), and a pending database's advice to provision a tenant again was wrong when it still had one.

### The fixes, checked again {#tenth-review-third-pass-fixes}

The reviewer then attacked these fixes too, before any of them was committed. These were problems in earlier releases too:

| Finding | Severity | Status in 0.5.0-beta.1 |
|---|---|---|
| **V10-16**: `tenants:create-database --migrate`, run between a restore's drop and its new database, made an empty one that the tenant was then served from, and the backup was refused from then on | High | **Fixed**: provisioning holds the drop lock too, from its check until the database has its marker. Test: `a_restore_with_a_create_in_between_is_served` |
| **V10-17**: two restores of one tenant shared names. On PostgreSQL a repeated rename, or a late drop of a scratch database, could take the other's copy. On MySQL a `mysql` client that outlived its restore could load older data into the next one | High, after a lost connection | **Fixed**: each PostgreSQL restore has a scratch database of its own and settles a lost rename by the database's OID, and the MySQL client holds a lock the next restore waits for. Tests: `a_repeated_rename_doesnt_take_an_empty_copy`, `a_repeated_rename_doesnt_take_the_others_copy`, `a_late_drop_of_a_copy_leaves_the_next_restores`, `a_slow_load_doesnt_write_into_the_next_restore`, `a_load_that_starts_without_the_lock_does_nothing` |
| **V10-18** (MySQL): a rotation that another process had overtaken could lock the tenant's account | Medium | **Fixed** with V10-12. Test: `an_overtaken_rotation_doesnt_lock_the_account` |

The rest were mistakes in the fixes themselves, and no release has them:

- The connection pool could replace the lock's session just before the `DROP DATABASE`, so it went out without the lock. That session can't be replaced now (`a_drop_isnt_sent_on_a_session_without_the_lock`).
- Several `tenants:migrate-fresh` at once could all fail and leave no database (`migrate_fresh_twice_at_once_leaves_a_database`).
- A rotation that had been overtaken could leave the account with a password nobody had stored (`a_repair_doesnt_undo_the_next_ones`, `an_overtaken_mysql_rotation_leaves_the_stored_password`, `an_overtaken_postgres_rotation_leaves_the_stored_password`).
- A MySQL restore that lost only its central row waited for itself (`a_restore_that_loses_only_the_row_goes_on`).
- A claim that lost its locks could leave a database under the tenant's name (`a_claim_that_lost_its_locks_leaves_nothing`).
- On SQLite, one tenant's migration could hold up every other tenant's drop (`a_tenants_migration_doesnt_hold_up_other_tenants_drops`).

### A last look {#tenth-review-last-look}

Its next look at those fixes found these. Most were in earlier releases too, and a lost connection sets them all off:

| Finding | Severity | Status in 0.5.0-beta.1 |
|---|---|---|
| **V10-19**: a restore that lost its lock with the reply to its drop went on after another process had removed the tenant, and brought all its data back | High | **Fixed**: it looks at the tenant's row again. Tests: `a_restore_doesnt_bring_back_a_removed_tenant`, `a_restore_doesnt_replace_a_tenant_made_again` |
| **V10-20**: a `tenants:create-database` that had lost its lock could make its empty database in a restore's place, and the backup was then refused | High | **Fixed**: a new database is made on the session that holds the lock. Test: `a_create_that_lost_its_lock_doesnt_take_a_restores_place` |
| **V10-21** (with an account per tenant): a drop that lost its locks went on to delete the account of a tenant made again since. Its files too, which the author found while fixing it | High | **Fixed**: neither goes while the tenant has a database again. Tests: `a_drop_that_lost_its_locks_leaves_the_next_mysql_user` and `…_postgres_roles` |
| V10-22 (MySQL with a user per tenant): a rotation that couldn't reach the server to try its new password locked the tenant's account | Medium | **Fixed**: only the server's own refusal locks it. Test: `a_rotation_that_cant_connect_doesnt_lock_the_tenant` |
| V10-23 (MySQL): a restore that stopped before its new database had a marker couldn't be run again, and a marker sent twice could make the next restore fail | Medium | **Fixed**. The first fix left out tenants whose row stores no identity, which the reviewer found. Tests: `a_restore_that_stops_before_its_marker_can_be_run_again`, `a_repeated_marker_doesnt_break_the_next_restore` |
| V10-24 (PostgreSQL with a role per tenant): two `--rotate --repair` at once could leave the role with a password nobody had stored | Medium | **Fixed**. Test: `an_overtaken_postgres_repair_leaves_the_stored_password` |
| V10-25 (MySQL with a user per tenant), found by the author: after a rotation that lost its lock, `--discard-old` could discard the stored password | Low | **Fixed**: the account gets it back. Test: `a_rotation_that_cant_connect_doesnt_lock_the_tenant` |
| **V10-26**: a `tenants:create-database` that lost its connections and failed could drop the database, and the MySQL user, of a tenant that a second run had finished meanwhile | High | **Fixed**: it drops only a database no other run has continued, and the account only with it. Tests: `a_failed_run_leaves_what_the_next_one_finished`, `…_with_mysql_users`, `…_with_postgres_roles` and `a_late_ready_isnt_dropped` |
| **V10-27** (MySQL): a restore cut while the backup's marker replaced its own left a database that no command would touch, the restore included | High | **Fixed**: the marker is loaded beside it and swapped in whole. Test: `a_restore_cut_at_its_marker_can_be_run_again` |
| V10-28 (PostgreSQL, and SQLite after a killed restore): the copy a cut restore had loaded stayed after its tenant was removed | Medium | **Fixed**: removing the tenant drops it. Tests: `a_removed_tenants_copy_goes_too`, `a_removed_tenants_copied_file_goes_too` |
| **V10-29**: a `tenants:drop-database` that lost its connections after its check marked the database of a tenant made again since `dropping`. Every command refused it but another removal, which its error asked for | High | **Fixed**: only the database that was checked is marked. Tests: `a_late_removal_leaves_the_next_tenant` and `…_with_mysql_users` |
| V10-30 (MySQL with a user per tenant): `--discard-old` that couldn't connect right after it discarded the stored password left the tenant locked out until it was run again | Low | **Fixed**: it tries for a while. Test: `a_discard_that_cant_connect_doesnt_lock_the_tenant` |
| V10-31 (with an account per tenant): a removal that loses both its locks between its last check and its `DROP USER` or `DROP ROLE` can drop the account of a tenant made again since. Its data stays | Low | **Documented** in [Known limits](/project/known-limits), narrowed to that one statement, and on PostgreSQL to roles that haven't been granted anything yet (`a_late_drop_of_postgres_roles_leaves_the_next_tenants`). `tenants:db-users` makes the account again |
| V10-32: a removal that lost its connections as it cleared the tenant's stored identity cleared it again after another process had restored the tenant, which was then refused until `tenants:record-identity`. Only when its database was missing | Low | **Fixed**: it looks at its lock again, and gives the identity back. Test: `a_late_clear_leaves_the_restored_tenant` |
| V10-33 (MySQL with a user per tenant): a rotation that lost its connections locked the account after another process had put it right with `--discard-old` | Medium | **Fixed**: once its lock was lost it gives the account the stored password. Test: `a_rotation_overtaken_by_a_discard_doesnt_lock_the_account` |

The rest were mistakes in the fixes, and no release has them:

- The first fix of V10-29 could still mark a tenant that had been restored since as being dropped (`a_failed_removal_leaves_the_restored_tenant` and `…_untracked_tenant`).
- A MySQL restore that another had overtaken as it put its marker in place said to run it again, which would have thrown away what the tenant had written since (`a_restore_overtaken_at_its_marker_says_so`).
- A MySQL backup with a routine whose text looks like the marker's own statements couldn't be restored (`a_backup_with_the_markers_line_in_a_routine_restores`).
- A removal failed when a restore's own drop of its copy ran first (`a_removal_goes_on_when_a_restores_copy_went_first`).
- An application that spawned `provision_from_pending` could stop compiling (`tests/spawned_claim.rs`).
- An `init-command` in the user's `~/.my.cnf` could switch off the check a restore's `mysql` client begins with.

### Where it ended {#tenth-review-verdict}

The reviewer ran its connection-loss sweeps against the fixes above, with tracked and untracked tenants and with MySQL users. All six fixes of the second pass hold: V10-3, V10-5, V10-6, V10-7 and V10-8, and V10-9 as documented. It found no way left to lose data, to reach another tenant's, or to leave a lock held. The last six sweeps, of restores, removals and rotations, lost the connection at every statement; the earlier ones skipped some.

Those last sweeps found two smaller problems, which 0.5.0-beta.1 has: a removed tenant's data left in a restore's copy on PostgreSQL ([issue 40](https://github.com/jonobuilds/laravel-rust-tenancy/issues/40)), and a rotation beside `--discard-old` that locks the tenant out on MySQL ([issue 41](https://github.com/jonobuilds/laravel-rust-tenancy/issues/41)). Both are fixed in 0.7.0-beta.1, with the reviewer's tests.

It could only read two parts: PostgreSQL's role statements, which need a role with `CREATEROLE` and are tested in CI, and tenants on registered servers.

## Eleventh review {#eleventh-review}

A reviewer who hadn't seen the work read and attacked the port to Laravel Rust 0.7 (0.7.0-beta.1), before its release: authentication on API routes, two-factor authentication, access tokens, the write guard, and the two fixes above. It found no data loss and no stuck lock.

| Finding | Severity | Status in 0.7.0-beta.1 |
|---|---|---|
| **V11-1**: on a route where `StartSession` came after `BindSessionToTenant`, a session cookie sent as `laravel%5Fsession` wasn't recognised, and could sign in as another tenant's user before the request failed. No release has it | Medium | **Fixed**: cookie names are read as the framework reads them. Tests: `a_respelled_cookie_doesnt_sign_in_after_the_binding`, `a_respelled_cookie_is_refused_on_a_bound_route` |
| **V11-2** (MySQL with a user per tenant): a rotation that had lost its connection could store its password while `--discard-old` was putting the stored one back, and the tenant was locked out until `--rotate --repair`. In earlier releases too | Low to medium | **Fixed**: `--discard-old` reads the stored password again. Test: `a_password_stored_during_a_discards_restore_logs_in` |
| V11-3: in single-database mode, `tenants:run auth:prune-tokens --tenant=acme` deleted every tenant's expired tokens. No release has it | Low | **Fixed**: refused in that mode. Test: `pruning_one_tenants_tokens_is_refused_in_a_single_database` |

It could only read PostgreSQL's role statements, handoff, impersonation and login throttling, and it didn't test Redis, tenants on registered servers or a deploy with two versions running.

## Twelfth review {#twelfth-review}

It looked at three features that were marked experimental for want of a review, in 0.7.0-beta.3. The reviewer, a Claude session that hadn't written them, also fixed what it found. Each fix was shown to matter by its test, which failed before the fix. Another model, Claude Sonnet, then reviewed the syncing fixes.

**Resource syncing** had six problems, all in every release that has the feature, and the second reviewer found five more (R12-7 to R12-11):

| Finding | Severity | Status in 0.7.0-beta.4 |
|---|---|---|
| **R12-1**: a push that had read the central row before it changed could write last, and leave the old row in a tenant | Medium | **Fixed**: each copy has a lock, and the central row is read under it. Test: `an_older_push_doesnt_overwrite_a_newer_one` |
| **R12-2**: a push beside a `detach` could bring the tenant's copy back, with no record that it was there | Medium | **Fixed** by the same lock. Test: `a_push_doesnt_bring_back_a_detached_copy` |
| R12-3: an `attach` beside a push could leave the old row | Low | Fixed by the same lock. Test: `an_attach_beside_a_push_leaves_the_newest_row` |
| **R12-4**: the records of a removed tenant stayed unless the application deleted them, so the next tenant with its key was given the old one's rows | Medium | **Fixed**: removing a tenant deletes them. An application that removes tenants its own way still has to call `syncing::forget_tenant`. Test: `a_new_tenant_with_a_used_key_gets_no_copies` |
| **R12-5**: of two resources registered under one name, `tenants:sync` used the last for both, and could delete the other's copies | Medium | **Fixed**: it refuses to run. Test: `two_resources_with_one_name_are_refused` |
| R12-6: a central row that couldn't be read stopped `tenants:sync` for every other row | Low | Fixed: it fails alone. Test: `a_row_that_cant_be_read_doesnt_stop_the_others` |
| **R12-7**: an `attach` read the central row before it recorded the copy, so a push in between missed the tenant, which kept the old row | Medium | **Fixed**: it records the copy first. Test: `a_push_sees_a_copy_that_is_being_attached` |
| **R12-8**: a `pull` listed the tenants before it changed the central row, so one attached meanwhile kept the old row. A tenant detached meanwhile could still change the row | Medium | **Fixed**: it lists them afterwards, and holds the lock on the tenant's copy while it reads it and writes the row. Test: `a_pull_reaches_a_tenant_attached_meanwhile` |
| R12-9: an `attach` beside the removal of its tenant could leave a record for the next tenant with the key | Low | Fixed: it looks the tenant up again once the copy is recorded, and a deletion forgets the records after the handler. Tests: `an_attach_beside_a_removal_records_nothing`, `a_copy_attached_during_a_deletion_leaves_no_record` |
| R12-10: a lock lost while a copy was being written went unnoticed | Low | Fixed: the call fails. Test: `a_lock_lost_during_the_write_is_reported` (PostgreSQL) |
| R12-11: with a read replica that lags, syncing could miss a record or write an old row | Low | Fixed: it reads from the writer. Test: `syncing_reads_no_lagging_replica` |

A push that loses its lock writes nothing and says so (`a_push_that_lost_its_lock_writes_nothing`, PostgreSQL).

**Row-level security** held: a model whose key was changed to another tenant's, raw SQL without the tenant, a task that lost its scope, and a connection replaced after it was lost all stayed inside the tenant (`tests/review12_rls.rs`). Single-database mode is supported with it, and experimental without. One limit wasn't documented: when central code logs in as a role that policies don't apply to, naming that connection inside a tenant's scope reads every tenant's rows (`known_limit_a_central_role_that_bypasses_policies_reads_every_row`). See [Central code](/database/row-level-security#central-code).

**`tenants:restore`** had already been attacked in the [eighth](#eighth-review) and [tenth](#tenth-review) reviews, and its label said otherwise. This one read what changed since, mostly how the maintenance state is kept and how old MySQL backups are read, and found nothing new to fix. It didn't repeat the tenth review's connection-loss sweeps itself: they're part of the suite. One thing wasn't documented: [synced copies are as in the backup](/features/backups#restoring-a-tenant).

## Thirteenth review {#thirteenth-review}

It looked at scheduled deletion and login handoff, the last two features marked experimental for want of a review. The reviewer, a Claude session that hadn't written them, also fixed what it found. Each fix's test failed before the fix.

| Finding | Severity | Status in 0.7.0-beta.4 |
|---|---|---|
| **R13-1**: a `tenants:delete-due` that stalled for more than 15 minutes didn't notice that another run had taken over its deletion. If the key was a new tenant's by then, and the tenant stored no database identity, the stalled run dropped the new tenant's database and deleted its row | Medium | **Fixed**: a run renews its claim while it works, checks it before each step that deletes, and stops when it's lost. Tests: `an_overtaken_run_leaves_a_new_tenant_alone`, `a_slow_deletion_keeps_its_claim` |
| R13-2: a panic in one tenant's deletion ended the whole run, and the next run began with the same tenant, so the others were never deleted | Low | Fixed: it's that tenant's failure. Test: `a_panic_leaves_the_other_tenants_to_be_deleted` |
| R13-3: a handoff or an impersonation followed at once could be refused, when a read replica didn't have its token yet | Low | Fixed: the token is read from the writer. Test: `a_token_works_before_it_reaches_a_replica` |

**Login handoff** held otherwise. The review found no way to use a token twice, late, on another tenant or a central domain, for another user type or purpose, or to get around two-factor authentication. Two things weren't documented: [whoever opens the link is signed in](/features/login-handoff#handing-a-user-over), and its tokens' rows are never deleted.

**The fixes of both reviews** were then looked at by Claude Sonnet. It found a bug in R13-1's fix, where two renewals at once could make a run think that it had been overtaken, and a step before the first check. Both were fixed, and the result wasn't reviewed again. Two limits it found are documented: [rows written while a tenant is removed](/features/scheduled-deletion#delete-rows), and a handler that never returns.

**Scheduled deletion** has one limit that wasn't documented: where a tenant stores no database identity, a deletion still scheduled when its key is given to a new tenant [deletes the new one](/features/scheduled-deletion#withdrawn).

The tests are in [`tests/review13_deletion.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review13_deletion.rs) and [`tests/handoff.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/handoff.rs).

## Running the review tests

Each review's tests run with the rest of the suite. The finding tests that are still ignored are documented limits, and fail by design with `-- --ignored`:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review3
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review4 --test review4_fixes --test review4_verify --test review5
```

See [Known limits](/project/known-limits) for everything that remains.
