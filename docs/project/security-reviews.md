# Security reviews

The package was reviewed three times before its first release. Each review had one question: **can one tenant read, write or affect another tenant's data, or can tenant-scoped code run with no tenant or the wrong one?** Each finding came with a test that asserts the safe behaviour, so it failed until the finding was fixed. Nothing under `src/` was changed by a reviewer.

The full reviews, with every finding, its evidence and the author's record of each fix, are in the repository:

| Review | Reviewed | Reviewer | Evidence |
|---|---|---|---|
| [REVIEW.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW.md) | 1st December 2026, commit `cd2af12` (milestone 6), `laravel-rust` 0.1.2 | The agent that wrote the package, attacking it as an outsider would | [`tests/review.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review.rs) |
| [REVIEW-2.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-2.md) | 1st December 2026, commit `e8f522b`, `laravel-rust` 0.1.2 | A reviewer who did not write the package | [`tests/review2.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review2.rs) |
| [REVIEW-3.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/REVIEW-3.md) | 1st December 2026, commit `74cf7e9`, `laravel-rust` 0.1.2 | A reviewer who did not write the package; scope: the fixes for the first two reviews | [`tests/review3.rs`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/tests/review3.rs) |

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

## Running the review tests

Each review's tests run with the rest of the suite. The finding tests that are still ignored are documented limits, and fail by design with `-- --ignored`:

```bash
TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres cargo test --all-features --test review3
```

See [Known limits](./known-limits) for everything that remains.
