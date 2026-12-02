# Security reviews

The package was reviewed three times before its first release, and a fourth time before 0.1.0-beta.3, which added MySQL, SQLite and the tenant lifecycle. Each review had one question: **can one tenant read, write or affect another tenant's data, or can tenant-scoped code run with no tenant or the wrong one?** Each finding came with a test that asserts the safe behaviour, so it failed until the finding was fixed. Nothing under `src/` was changed by a reviewer.

The full reviews, with every finding, its evidence and the author's record of each fix, are in the repository:

| Review | Reviewed | Reviewer | Evidence |
|---|---|---|---|
| [REVIEW.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW.md) | 1st December 2026, commit `cd2af12` (milestone 6), `laravel-rust` 0.1.2 | The agent that wrote the package, attacking it as an outsider would | [`tests/review.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review.rs) |
| [REVIEW-2.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-2.md) | 1st December 2026, commit `e8f522b`, `laravel-rust` 0.1.2 | A reviewer who did not write the package | [`tests/review2.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review2.rs) |
| [REVIEW-3.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-3.md) | 1st December 2026, commit `74cf7e9`, `laravel-rust` 0.1.2 | A reviewer who did not write the package; scope: the fixes for the first two reviews | [`tests/review3.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review3.rs) |
| [REVIEW-4.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-4.md) | 2nd December 2026, branch `beta-3` at `2bdafeb`, `laravel-rust` 0.1.4 | A reviewer who did not write the package; scope: 0.1.0-beta.2 to beta.3 (MySQL, SQLite, both modes on every driver, the tenant lifecycle) | [`tests/review4.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4.rs), and the fixes' own tests in [`tests/review4_fixes.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review4_fixes.rs) |

## First review

Fourteen findings (F1 to F13, and F1b), one critical and four high. The critical one: **sessions weren't bound to a tenant**, so a login on tenant A was accepted on tenant B. The high ones: in single-database mode, a user of one tenant was accepted on another through remember-me cookies, password login and API tokens; a template URL with `?dbname=` sent every tenant to one database; writes from `for_tenant()` and upserts didn't check the tenant column; and an empty `database_prefix` let a tenant key name any database.

**Outcome:** `BindSessionToTenant`, `TenantUsers` and `EnsureUserBelongsToTenant`; the template and prefix are refused at registration and boot; `JobTenant::scope` for `failed` hooks and callbacks; tenant-segmented cache stores; connection names checked against their tenant; `tenants:drop-database` restricted to known tenants or `--orphan`. Relations not being tenant-scoped in single-database mode (F12) is deferred to row-level security in 0.2.

## Second review

Eight findings (R2-1 to R2-8), two high, both in database-per-tenant mode. **The tenant key and the tenant connection were two separate task-locals, and the framework could reset one without the other.** A job run inline kept the key but queried the central database, so `for_tenant()` and `TenantRef::load` returned central rows (R2-1). A streamed response body ran after the scope had ended and sent central rows to a tenant's client (R2-2). In single-database mode, the write guard was a string match the query builder got past, and a scoped `truncate` emptied every tenant's rows.

The reviewer's verdict was not to publish as it stood, and to keep single-database mode behind its experimental warning.

**Outcome:** the scope became one value, the key with its connection, and every tenant helper checks it through `tenancy::checked_key()` (fails closed with `ScopeConnectionMismatch`). `tenancy::stream` re-enters the scope for streamed bodies. The single-database write guard became an allowlist. The central-connection rule and `tenants:doctor` were added. Host normalisation, tenant-bound signed URLs, lowercase-only keys and the default-cache boot check followed from its other findings and suspicions.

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

## Running the review tests

Each review's tests run with the rest of the suite. The finding tests that are still ignored are documented limits, and fail by design with `-- --ignored`:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review3
TENANCY_TEST_DRIVER=sqlite cargo test --all-features --test review4 --test review4_fixes
```

See [Known limits](./known-limits) for everything that remains.
