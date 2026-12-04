# Console commands

The commands need a driver feature (`postgres`, on by default, `mysql` or `sqlite`), and the application must register its finder, with enumeration. `tenants:migrate` and `tenants:migrate:status` also need its tenant migrations. See [Migrations and console commands](/database/migrations). The commands work on tenants the finder knows, and run the same code as `Tenants::resume_provisioning` (with `IfReady::Migrate`) and `Tenants::deprovision`: see [Creating and removing tenants](/database/creating-and-removing-tenants).

| Command | What it does |
|---|---|
| `tenancy:install [--model=NAME] [--key=COLUMN] [--single-database] [--dry-run] …` | Write `src/tenancy.rs` and the tenants' central migration into a new application. Registered by `install::Installer`, not by `TenancyServiceProvider`. Never overwrites a file. See [Installation](/guide/installation#or-let-tenancy-install-write-the-setup) |
| `tenants:list [--tenant=KEY] [--json]` | Each tenant's key, connection, database and whether the database exists. In single-database mode, the key and connection only. `--json` prints a JSON array for scripts: see [Output for scripts](#output-for-scripts) |
| `tenants:usage [--tenant=KEY] [--disk=NAME]... [--json]` | Each tenant's database size (database-per-tenant mode) and, for each disk named, how many files it has there and their size. An unknown disk is refused before any tenant is read. A tenant that can't be measured is reported and the rest go on; exits with 1 if any failed. See [Output for scripts](#output-for-scripts) |
| `tenants:migrate [--tenant=KEY]` | Run pending tenant migrations, one tenant at a time, and mark each tenant ready when its run finishes. It continues past failures, prints a summary, and exits with 1 if any tenant failed |
| `tenants:migrate:status [--tenant=KEY]` | Each tenant migration's batch, `Pending`, or on MySQL `Partially applied` |
| `tenants:mark-ready [--tenant=KEY]` | Give each fully migrated tenant database a `ready` marker, with an identity, after checking every registered tenant migration is recorded as applied; report and skip the rest, for `tenants:migrate`. Run it once after upgrading from 0.1.0-beta.1 or beta.2, and for a database restored from a backup. Exits with 1 if any tenant was skipped |
| `tenants:record-identity --tenant=KEY` or `--all` `[--dry-run]` | For tenants that [store their database identity](/database/database-identity): store the identity of each selected tenant's existing, ready database on its row, where none is stored. A stored identity that differs is reported and left alone. **It adopts the database for the tenant**: run it once after upgrading to 0.1.0-beta.4, after `tenants:doctor` finds no orphan. One of the two options is required. Each line says whether it recorded the identity the marker already carried, wrote a new one (a marker without one), or refused and why. `--dry-run` prints the same for each tenant and changes nothing. Exits with 1 if any tenant failed (or, with `--dry-run`, would be refused) |
| `tenants:create-database [--tenant=KEY] [--migrate]` | Create missing tenant databases, skipping existing ones. With `--migrate`, provision each tenant: migrate it and mark it ready. Without it, the tenants stay [not ready](/database/creating-and-removing-tenants#not-ready-tenants). Safe to re-run after a partial failure |
| `tenants:seed [--tenant=KEY] [--seeder=NAME] [--force]` | Run the registered [tenant seeders](/database/seeding-and-fresh) in each selected tenant, inside its scope. `--force` is required in production |
| `tenants:migrate-fresh [--tenant=KEY] --force [--production] [--seed]` | Drop, recreate and migrate each selected tenant's database, then optionally seed it. Refuses without `--force`, outside `local` and `testing` without `--production`, the central and template databases, and a database that isn't the tenant's own. See [Starting over](/database/seeding-and-fresh#starting-over-tenants-migrate-fresh) |
| `tenants:down [--tenant=KEY] [--message=TEXT] [--retry=SECONDS]` | Put tenants into [maintenance](/features/maintenance): requests get `503` (`TenantInMaintenance`) before tenant code runs, and their queued jobs are released. Every tenant without `--tenant` |
| `tenants:up [--tenant=KEY]` | Bring tenants out of maintenance |
| `tenants:drop-database --tenant=KEY --force [--orphan]` | Drop one tenant's database. The finder must know the key; for a prefixed database whose tenant is gone, pass `--orphan` (refused for a known tenant). The central and template connections' databases are never dropped |
| `tenants:db-users [--tenant=KEY] [--rotate [--repair] \| --discard-old] [--dry-run]` | With `tenant_database_users`: on MySQL, [a user per tenant](/database/mysql#a-mysql-user-per-tenant); on PostgreSQL, [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant). Create a tenant's account where it has none (on PostgreSQL, a tenant that has roles is granted what its database holds again). `--rotate` gives each a new password, logged in with before it's stored, keeping the previous one working; `--discard-old` stops the previous one. A rotation that fails leaves the stored password working. When the server rejects the stored password, `--rotate` refuses and `--rotate --repair` discards it and gives the account a new one (on MySQL, an account the package locked; on PostgreSQL, a role that changed its own password, whose sessions are ended); `--repair` refuses when the stored password still logs in, and any other failure changes nothing. On PostgreSQL it also makes a tenant's missing roles again. Each tenant's changes are made under its lock, and end by logging in with what's stored. On PostgreSQL, without `--rotate` or `--discard-old`, it first revokes `PUBLIC`'s `CONNECT` on the central database when the admin account owns it, or prints the statement for its owner to run. `--dry-run` says what it would do for each tenant (grants, revokes, roles it would make again, the rotation and whether it's a repair, and what would fail) and changes nothing. Exits with 1 if any tenant failed |
| `tenants:run COMMAND [--tenant=KEY]... [--chunk=COUNT] [--stop-on-failure] [-- ARGS...]` | Run one of the application's own commands, registered with `TenantCommands`, in each selected tenant's scope, one tenant at a time. Refuses unregistered commands and the package's `tenants:*` commands. Continues past a failing tenant unless `--stop-on-failure`, and exits with 1 if any failed. See [Running commands for tenants](/features/running-commands) |
| `tenants:backup --to=DIR [--tenant=KEY]... [--chunk=COUNT]` | Database-per-tenant mode only. Back up each selected tenant's database to `DIR/{key}.pgdump`, `.sql` or `.sqlite`, readable by its owner only, with a manifest encrypted with the application key beside it. Never overwrites a backup. Continues past a failing tenant, and exits with 1 if any failed. See [Backing up and restoring tenants](/features/backups) |
| `tenants:restore --tenant=KEY --from=FILE --force [--production]` | **Experimental.** It drops and recreates the tenant's database, and has not had an independent review. Database-per-tenant mode only. Replace one tenant's database with a backup `tenants:backup` made, after checking its manifest decrypts with this application's key and matches the tenant, the driver and the file. Refuses without `--force`, outside `local` and `testing` without `--production`, for a protected database, and while `tenant_database_users` is on. Take the tenant down first. See [Backing up and restoring tenants](/features/backups) |
| `tenants:schedule-deletion --tenant=KEY [--days=N] [--hours=N]` | **Experimental.** It drops tenant databases and accounts unattended, from the scheduler, and has not had an independent review. Schedule the tenant's deletion after the grace period (none by default). See [Scheduled deletion](/features/scheduled-deletion) |
| `tenants:cancel-deletion --tenant=KEY` | **Experimental.** Cancel a scheduled deletion that no run has claimed yet |
| `tenants:delete-due [--dry-run]` | **Experimental.** It drops tenant databases and accounts unattended, from the scheduler, and has not had an independent review. Deprovision each due tenant (database per tenant), call the application's `TenantDeletions` handler, and forget the deletion; a failed step is retried after the claim timeout. `--dry-run` lists the due tenants. Exits with 1 if any failed. See [Scheduled deletion](/features/scheduled-deletion) |
| `tenants:sync [--resource=NAME]... [--tenant=KEY]...` | **Experimental.** It writes into every tenant that holds a copy, and has not had an independent review. Push every recorded copy of the resources registered with `SyncedResources` again, each in its tenant's scope. Refuses a resource that isn't registered. Continues past a failing copy, and exits with 1 if any failed. See [Syncing central rows into tenants](/features/resource-syncing) |
| `tenants:doctor [--revoke-admin-memberships]` | List every declared tenant table that also exists in the central database, and say whether it's in `shared_tables`. In database-per-tenant mode, also list **orphaned databases**: every database under the tenant prefix (on SQLite, every file in the directory) whose key has no tenant the `Tenants` finder knows, and tenants that [track their database identity](/database/database-identity) but have none recorded while their database exists (each with the `tenants:record-identity` command to run). With [per-tenant MySQL users](/database/mysql#a-mysql-user-per-tenant), also tenants whose account has no stored credential, an empty one, or accepts an empty password, and accounts that outlived their database. With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant): tenants whose stored credential is missing or doesn't log in, tenant roles that can read too little or own something, roles that outlived their tenant, settings tenant roles gave themselves, and memberships the admin account still holds in a tenant role (`--revoke-admin-memberships` revokes them); and, as a warning, every database a tenant role can connect to besides its own, with the statement to close the central one. Exits with 1 if any table isn't shared, any orphan is found, any identity isn't recorded, any MySQL or PostgreSQL credential is missing or doesn't work, or any of those PostgreSQL problems is found. On PostgreSQL without a role per tenant it also warns, without failing, when the tenant connections' role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database: see [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do). See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) |

## Options

| Option | Commands | Meaning |
|---|---|---|
| `--tenant=KEY` | `tenants:list`, `tenants:usage`, `tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:create-database` | Only this tenant, by key |
| `--chunk=COUNT` | The same six | How many tenants to read at a time. Default 100 |
| `--tenant=KEY`, `--all` | `tenants:record-identity` | One tenant, or every tenant; one is required. `--chunk` applies too |
| `--migrate` | `tenants:create-database` | Run tenant migrations after creating each database, or on databases that already exist |
| `--tenant=KEY` | `tenants:drop-database` | Required. The tenant whose database to drop |
| `--force` | `tenants:drop-database` | Confirm dropping the database. Nothing is dropped without it |
| `--orphan` | `tenants:drop-database` | Drop the database of a key that no tenant has any more. Refused for a known tenant |

`tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:record-identity`, `tenants:down`, `tenants:up`, `tenants:migrate-fresh`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Console success and info messages go to standard error, so a script that checks `tenants:doctor` output must capture `2>&1`.

## Output for scripts

`tenants:list --json` prints one JSON array on standard output and nothing else there (messages and errors go to standard error), an object per tenant in key order:

```json
[
  {"key": "acme", "connection": "tenant_acme", "database": "tenant_acme", "database_exists": true}
]
```

In single-database mode `database` and `database_exists` are `null`: a tenant has no database of its own. No tenants prints `[]`. `--tenant` and `--chunk` apply as for the table.

`tenants:usage --json` prints the same kind of array, with each tenant's sizes in bytes:

```json
[
  {"key": "acme", "database": "tenant_acme", "database_bytes": 7655939,
   "storage": {"local": {"files": 1, "bytes": 52}}, "error": null}
]
```

- **`database_bytes`** is PostgreSQL's `pg_database_size`; on MySQL, the tables' and indexes' sizes as `information_schema.TABLES` estimates them, which the server caches for `information_schema_stats_expiry` (a day by default), so recent writes may not show; on SQLite, the database file and its write-ahead log. `null` when the database doesn't exist, and in single-database mode, where `database` is `null` too.
- **`storage`** has an entry per `--disk`, counting every file under the tenant's [storage prefix](/features/storage). It reads each file's size, which on a remote disk is a request per file: name only the disks you need. Without `--disk` it's `{}`.
- **`error`** says why a tenant couldn't be measured; the command then exits with `1`. What was measured before the failure is still in the object.

`tenants:run` runs only commands registered with `TenantCommands`: the framework has no public API for one command to run any other, so the package keeps its own list of the commands it may run, and runs each in this process. See [Running commands for tenants](/features/running-commands).
