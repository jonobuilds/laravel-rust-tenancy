# Roadmap

What's planned, and the [known limits](/project/known-limits) each step closes. Nothing here is in a released version yet. Planned work isn't given a version number until it's released: a release that only re-pins `laravel-rust` can come first and take the next number. See the [changelog](/project/changelog) for what each release contains.

## Next feature release

- **A runtime role for PostgreSQL tenant connections**: tenant connections log in as a role without `CREATEDB` that owns no database, so the server refuses server-wide statements (altering, renaming or dropping databases, changing role defaults) whatever SQL reaches it, `DO` blocks and functions included. The package's text refusal, added in 0.1.0-beta.6, stays as a second layer. See [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do).
- **A compare-and-set identity store**: provisioning stores a new identity on the row only if the row still holds what the run read, so two runs for one tenant can't leave it refused by its own identity (V5-1). See [Two runs for one tenant at once](/database/creating-and-removing-tenants#two-runs-for-one-tenant-at-once).
- **Accept the new SQLite URL options in the template check**: `journal_mode`, `synchronous` and `busy_timeout`, which `laravel-rust` 0.1.5 applies and which don't change where a connection goes. The check refuses them today, so a template that sets one doesn't boot (see [SQLite](/database/sqlite)).

## 0.2: isolation the database enforces

- **Row-level security on PostgreSQL**, for single-database mode. Each tenant transaction starts with `SELECT set_config('app.tenant_id', $1, true)`, with the key bound, and tenant tables carry `FORCE ROW LEVEL SECURITY` policies on it. The database then refuses another tenant's rows, whatever SQL reaches it. It replaces the single-database write guard on PostgreSQL. See [Row-level security in 0.2](/project/known-limits#row-level-security-in-0-2-postgresql-only).
- **`tenants:run`**, running another command for each tenant.

On MySQL and SQLite in single-database mode, and on SQLite in database per tenant, no database-enforced isolation is planned.

Framework support the package would build on, if Laravel Rust adds it: a way to sign a URL for another host (tenant-signed links on custom domains from jobs), and named session guards (impersonation for more than one user type per application).
