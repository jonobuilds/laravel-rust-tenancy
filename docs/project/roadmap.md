# Roadmap

What's planned, and the [known limits](/project/known-limits) each step closes. Nothing here is in a released version yet. Planned work isn't given a version number until it's released: a release that only re-pins `laravel-rust` can come first and take the next number. See the [changelog](/project/changelog) for what each release contains.

## Next feature release

Done on the next release's branch (the follow-ups to the seventh review's verification, each with a test in `tests/review7_followups.rs`):

- **Done: `TEMPORARY` revoked on every path.** A migration run that fails, and one that refuses a tenant for an unpinned `SECURITY DEFINER` routine, revoke `TEMPORARY` from the tenant's group and login roles first, as a successful run does.
- **Done: routines whose access list is unset.** Every grant run takes `EXECUTE` from `PUBLIC` on each routine the admin account owns whose access list is unset or grants `PUBLIC`, in any schema, so a routine a superuser hands the admin account is covered. PostgreSQL's built-in routines and extensions' are left alone.
- **Done (it already held): a routine that loses its pin loses the tenant's grant.** `tenants:migrate` runs the check with nothing pending too; the test shows the run fails naming the routine and the tenant's `EXECUTE` is gone.

Also done on the next release's branch:

- **Done: pending tenant databases.** Databases made and migrated ahead of time, claimed by a rename, on PostgreSQL and SQLite. See [Pending databases](/database/pending-databases).
- **Done: a tenant on its own database server.** `Tenant::database_server` names a server in a central registry, with an admin account per server, an account per tenant, TLS off loopback and a checked fingerprint, on PostgreSQL and MySQL. See [Database servers](/database/database-servers).
- **Done: `tenants:restore` with per-tenant accounts and on registered servers.** The restored database is granted to the tenant's own MySQL user or PostgreSQL roles under the tenant's lock, after a grant run's checks. See [Backing up and restoring tenants](/features/backups#per-tenant-accounts).
- **Done: lifecycle events.** `TenantProvisioned`, `TenantDeprovisioned`, maintenance and `DatabaseAccountRotated`, dispatched centrally once the operation's locks are released. See [Lifecycle events](/features/lifecycle-events).

Still open:

- **Large objects made before the switch to a role per tenant**: `tenants:db-users` gives the admin account's large objects in a tenant's database to the tenant's group, and `tenants:doctor` reports any left (V7-5).
- **Bounded per-tenant lock connections**: lock connections drawn from a pool of their own with a configurable size, so a burst of account changes can't exhaust the server's connections (V7-6).
- **An expired PostgreSQL password named as such**: `tenants:doctor` and `--rotate` read `VALID UNTIL` and say a password has expired, instead of treating it as one the tenant changed.

- **Moving a tenant between servers**: a command that copies a tenant's database to another registered server while it's down, then switches it. Refused today (see [Database servers](/database/database-servers#moving-a-tenant-between-servers)).
- **Pending pools on registered servers**: the pool is on the default server only.

- **A compare-and-set identity store**: provisioning stores a new identity on the row only if the row still holds what the run read, so two runs for one tenant can't leave it refused by its own identity (V5-1). See [Two runs for one tenant at once](/database/creating-and-removing-tenants#two-runs-for-one-tenant-at-once).
- **Accept the new SQLite URL options in the template check**: `journal_mode`, `synchronous` and `busy_timeout`, which `laravel-rust` applies since 0.1.5 and which don't change where a connection goes. The check refuses them today, so a template that sets one doesn't boot (see [SQLite](/database/sqlite)).

## Later: isolation the database enforces

- **Row-level security on PostgreSQL**, for single-database mode. Each tenant transaction starts with `SELECT set_config('app.tenant_id', $1, true)`, with the key bound, and tenant tables carry `FORCE ROW LEVEL SECURITY` policies on it. The database then refuses another tenant's rows, whatever SQL reaches it. It replaces the single-database write guard on PostgreSQL. See [Planned: row-level security](/project/known-limits#planned-row-level-security-postgresql-only).
- **A per-tenant owner role on PostgreSQL**, beside row-level security, which revisits ownership too. With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), what tenant migrations create would belong to a `NOLOGIN` role of the tenant's own instead of the admin account, so a `SECURITY DEFINER` routine runs with no more than that tenant's own privileges. The [unpinned-routine check](/database/postgresql#functions-that-run-as-the-admin-account) and default-deny `EXECUTE` stay beside it. See [Known limits](/project/known-limits).
- **Temporary tables for tenant roles on PostgreSQL**, with the owner role. 0.1.0-beta.7 grants tenant roles no `TEMPORARY`, because a temporary object can shadow what a routine owned by the admin account looks up; once migrations no longer create such routines as the admin account, `TEMPORARY` can be granted again.
- **Opaque tenant database names**: a database name that doesn't carry the tenant's key, so [listing the server's databases](/database/postgresql#what-every-tenant-role-can-see) doesn't list every tenant's key.

On MySQL and SQLite in single-database mode, and on SQLite in database per tenant, no database-enforced isolation is planned.

Framework support the package would build on, if Laravel Rust adds it: a way to sign a URL for another host (tenant-signed links on custom domains from jobs), and named session guards (impersonation for more than one user type per application).
