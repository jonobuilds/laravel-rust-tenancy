# Known limits

What the package can't check or prevent in v0.1, collected in one place. Each links to where it's explained. The [Roadmap](/project/roadmap) says which release closes which.

## Both modes

- **Queued mail and notifications can't be made tenant-aware** in this framework version. Send them from a `TenantAware` job. See [Queued jobs](/features/queued-jobs).
- **Job model fields** are reloaded by the framework on the central connection before job middleware runs. Use `TenantRef<M>`. See [Model fields: use `TenantRef<M>`](/features/queued-jobs#model-fields-use-tenantref-m).
- **Debounced jobs** dispatched inside a tenant scope aren't debounced. Nothing crosses tenants. See [Queued jobs](/features/queued-jobs).
- **Streamed response bodies and spawned tasks** don't carry the tenant unless you wrap them in `tenancy::stream` or start them with `tenancy::spawn`. In database-per-tenant mode an unwrapped one fails closed. See [Essentials](/guide/how-isolation-works#essentials).
- **Native SQLx queries** through `laravel::db::sqlx`, and queries on the raw pool from `AnyConnection::typed()`, aren't seen by `before_executing`, so they bypass every query guard and the execution-time scope check. See [Connections](/database/connections#what-the-checks-don-t-see).
- **`HeaderResolver` trusts a header the client chooses.** Use it only behind authentication that checks the caller may act for that tenant. See [Resolvers and middleware](/features/resolvers-and-middleware#headerresolver).
- **`tenants:run`** (running another command for each tenant) is deferred to 0.2.
- **Impersonation signs in through the one session guard** the framework registers per application; the token is bound to that user type. See [Impersonation](/features/impersonation).
- **Tenant-signed URLs can't be built from a job or command for a tenant on a custom domain**: the framework signs only for the host it builds a URL on. See [Tenant URLs](/features/tenant-urls#signed).
- **Tenant storage URLs from `url()` are public**, as the disk's are. See [Tenant storage](/features/storage#urls).

## Database per tenant

- **On SQLite, and on MySQL without `mysql_tenant_users`, database per tenant is application-level isolation.** Without per-tenant users every MySQL tenant connection logs in as the same user, which can name any database it was granted; on SQLite any connection can open any file it can reach. The package refuses the statements it recognises as reaching another database, but that's a backstop, not a boundary. Turn on [a MySQL user per tenant](/database/mysql#a-mysql-user-per-tenant) on MySQL. See [SQLite](/database/sqlite#isolation-between-tenants).
- **Per-tenant MySQL users need the central user to hold `CREATE USER`**, a server-wide privilege, and their passwords are kept encrypted with the application key in the central database. See [What the central user needs](/database/mysql#what-the-central-user-needs).
- **Maintenance and readiness aren't enforceable against tenant code that can run arbitrary SQL in its own database.** Both live in the tenant's `tenant_provisioning` marker, which raw DDL there can rewrite or guard with a trigger, so such a tenant can keep itself up through `tenants:down`, or make itself unreachable. It can't reach or affect another tenant, and which database a tenant is served is decided by its row ([Database identity](/database/database-identity)). Suspend a hostile tenant centrally. See [Maintenance mode](/features/maintenance#where-the-state-lives).
- **`tenants:down` reaches other processes within `readiness_revalidate_interval`** (30 seconds by default), unless `check_tenant_maintenance_per_request` is on, which costs one query per request. Maintenance mode exists only in database-per-tenant mode. See [Maintenance mode](/features/maintenance).
- **Readiness is per process**, and checked again only every `readiness_revalidate_interval` (30 seconds by default) or after a failed query. Within that window a process can enter a tenant whose database another process just dropped by hand. Its queries fail only while the database is missing or lacks what they ask for. A tenant that [stores its database identity](/database/database-identity) is checked at once when `Tenants::deprovision` or `Tenants::provision` changes its row; a change made outside them is seen at the next check. See [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process).
- **Tenants that don't store their database identity** (`StoredIdentity::Untracked`, the default) keep the limits of 0.1.0-beta.3: a database left behind after its tenant's row is deleted is served to the next tenant created with that key, and within the revalidation interval a tenant re-provisioned under the same key can be served mid-provisioning. The package logs a warning once per process. Store the identity; see [Database identity](/database/database-identity).
- **`tenants:record-identity` adopts databases.** It stores each selected tenant's existing database's identity on its row, trusting that the database is the tenant's. Run it once on upgrade, after `tenants:doctor`. See [Database identity](/database/database-identity#upgrading-existing-tenants).
- **The central and template connections must use one driver.** Mixed drivers refuse to boot. MariaDB isn't supported.
- **MySQL can't roll back schema changes.** A tenant migration that fails part-way is reported as partially applied and must be repaired by hand. See [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes).
- **SQLite allows one writer per tenant file**, and an open connection keeps working on a deleted file until it closes. See [SQLite](/database/sqlite).
- **Databases made outside `Tenants::provision`** aren't ready until marked with `tenants:mark-ready` or `provisioning::mark_ready`, except PostgreSQL databases from before 0.1.0-beta.3 whose registered tenant migrations are all applied. See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants).
- **A provisioning run that stops between creating a tracked tenant's database and writing its marker leaves a database nobody can continue.** The identity is stored on the row first, and the marker is the only proof a database carries it, so `tenants:migrate`, `resume_provisioning` and the `ProvisionTenant` job refuse it with `DatabaseIdentityMismatch`. Drop it with `tenants:drop-database --tenant=KEY --force` and provision again. Likewise, two runs racing to create the same tenant's database can leave the row holding the loser's identity: the tenant is refused, never served another database. See [Database identity](/database/database-identity#where-it-s-checked).
- **The central-connection rule watches the central connection by name**: a separate connection to the same database, on-demand or under another name, isn't watched. See [Tenant tables and the central rule](/database/tenant-tables#the-central-connection-rule).
- **`connection_cache_size` bounds idle connections, not open connections.** See [Connections](/database/connections).

## Single database (experimental)

- **Single-database mode is experimental on every driver.** Reads are scoped only through `for_tenant()`; the write guard is best effort and not a boundary against raw SQL; a model whose key is reassigned can update or delete another tenant's row; a task that loses the scope looks central. On PostgreSQL, row-level security in 0.2 addresses these. **On MySQL and SQLite no database-enforced isolation is planned**: scoping stays at the application level, which protects code that goes through the package and cannot stop a raw or unscoped query from crossing tenants. See [Single-database mode](/single-database).
- **Relations and eager loads aren't tenant-scoped.** Deferred to row-level security in 0.2 on PostgreSQL, with composite foreign keys documented meanwhile; on MySQL and SQLite, use composite foreign keys.
- **MySQL collations** that pad with spaces make `'acme'` equal `'acme '`. Give the tenant column a binary collation. See [MySQL](/database/mysql#collation-and-the-tenant-column).

## Row-level security in 0.2 (PostgreSQL only)

The intended design is a transaction-scoped helper that runs `SELECT set_config('app.tenant_id', $1, true)` with the tenant key as a **bound parameter**, as the first statement of each tenant transaction. The third argument, `is_local = true`, scopes the setting to that transaction, so it can't leak to the next user of the pooled connection. That makes it safe behind a transaction-mode PgBouncer, and it needs no per-tenant pools. Open questions for 0.2: how to make sure every tenant query runs inside such a transaction (with a `before_executing` guard?), and the `FORCE ROW LEVEL SECURITY` migration helper.

The framework changes the package would need are drafted in [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md).
