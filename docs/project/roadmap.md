# Roadmap

What's planned, and the [known limits](/project/known-limits) each step closes. Nothing here is in a released version yet.

## 0.1.0-beta.4: the database identity on the tenant row

Today readiness belongs to a tenant's database: its `tenant_provisioning` marker says `ready`, with a random identity. Whatever database carries a key's name is served for that key. Two known limits follow from that:

- **Orphaned databases.** A database left behind after its tenant's row is deleted is served to the next tenant created with that key. See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases).
- **The revalidation window.** Within `readiness_revalidate_interval`, a tenant re-provisioned under the same key can be served mid-provisioning. See [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process).

Beta.4 stores the database's identity **on the tenant row**. `provision` returns the identity of the database it created, the application stores it with the tenant (the built-in tenant model does this for you), and entering a tenant refuses a database whose marker's identity differs from the row's. A new tenant with a reused key then can't be served its predecessor's database, and a database being provisioned again has a new identity that no running process will accept until the row says so.

Until then: deprovision before deleting a tenant's row, run `tenants:doctor` to find orphans, and set `readiness_revalidate_interval` to zero if your application reuses keys.

## 0.2: isolation the database enforces

- **Row-level security on PostgreSQL**, for single-database mode. Each tenant transaction starts with `SELECT set_config('app.tenant_id', $1, true)`, with the key bound, and tenant tables carry `FORCE ROW LEVEL SECURITY` policies on it. The database then refuses another tenant's rows, whatever SQL reaches it. It replaces the single-database write guard on PostgreSQL. See [Row-level security in 0.2](/project/known-limits#row-level-security-in-0-2-postgresql-only).
- **Per-tenant database users on MySQL**, for database per tenant. Each tenant's database gets its own MySQL user, granted only that database, and tenant connections log in as it. The server then refuses another tenant's database, and the [backstop](/database/mysql#isolation-between-tenants) stops being the only check.
- **`tenants:run`**, running another command for each tenant.

On MySQL and SQLite in single-database mode, and on SQLite in database per tenant, no database-enforced isolation is planned.
