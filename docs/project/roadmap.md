# Roadmap

What's planned, and the [known limits](/project/known-limits) each step closes. Nothing here is in a released version yet.

## 0.1.0-beta.4 (in preparation)

- **The database identity on the tenant row**, closing [orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) and the [revalidation window](/database/creating-and-removing-tenants#readiness-is-per-process) for tenants that store it. See [Database identity](/database/database-identity).
- **A MySQL user per tenant**, making MySQL database-per-tenant mode supported. See [MySQL](/database/mysql#a-mysql-user-per-tenant).
- [Impersonation](/features/impersonation), [tenant storage](/features/storage), [maintenance mode](/features/maintenance), [seeding and `tenants:migrate-fresh`](/database/seeding-and-fresh), and [tenant URLs](/features/tenant-urls).

## 0.1.0-beta.5

- **A compare-and-set identity store**: provisioning stores a new identity on the row only if the row still holds what the run read, so two runs for one tenant can't leave it refused by its own identity (V5-1). See [Two runs for one tenant at once](/database/creating-and-removing-tenants#two-runs-for-one-tenant-at-once).

## 0.2: isolation the database enforces

- **Row-level security on PostgreSQL**, for single-database mode. Each tenant transaction starts with `SELECT set_config('app.tenant_id', $1, true)`, with the key bound, and tenant tables carry `FORCE ROW LEVEL SECURITY` policies on it. The database then refuses another tenant's rows, whatever SQL reaches it. It replaces the single-database write guard on PostgreSQL. See [Row-level security in 0.2](/project/known-limits#row-level-security-in-0-2-postgresql-only).
- **`tenants:run`**, running another command for each tenant.

On MySQL and SQLite in single-database mode, and on SQLite in database per tenant, no database-enforced isolation is planned.

Framework support the package would build on, if Laravel Rust adds it: a way to sign a URL for another host (tenant-signed links on custom domains from jobs), and named session guards (impersonation for more than one user type per application).
