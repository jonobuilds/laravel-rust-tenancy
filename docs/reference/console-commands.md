# Console commands

The commands need a driver feature (`postgres`, on by default, `mysql` or `sqlite`), and the application must register its finder, with enumeration. `tenants:migrate` and `tenants:migrate:status` also need its tenant migrations. See [Migrations and console commands](/database/migrations). The commands work on tenants the finder knows, and run the same code as `Tenants::resume_provisioning` (with `IfReady::Migrate`) and `Tenants::deprovision`: see [Creating and removing tenants](/database/creating-and-removing-tenants).

| Command | What it does |
|---|---|
| `tenants:list [--tenant=KEY]` | Each tenant's key, connection, database and whether the database exists |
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
| `tenants:db-users [--tenant=KEY] [--rotate \| --discard-old]` | With [per-tenant MySQL users](/database/mysql#a-mysql-user-per-tenant): create a user for each selected tenant that has none. `--rotate` gives each a new password, logged in with before it's stored, keeping the previous one working; `--discard-old` stops the previous one. A rotation that fails leaves the stored password working; an account the package locked is recovered by `--rotate`. Exits with 1 if any tenant failed |
| `tenants:doctor` | List every declared tenant table that also exists in the central database, and say whether it's in `shared_tables`. In database-per-tenant mode, also list **orphaned databases**: every database under the tenant prefix (on SQLite, every file in the directory) whose key has no tenant the `Tenants` finder knows, and tenants that [track their database identity](/database/database-identity) but have none recorded while their database exists (each with the `tenants:record-identity` command to run). With [per-tenant MySQL users](/database/mysql#a-mysql-user-per-tenant), also tenants whose account has no stored credential, an empty one, or accepts an empty password, and accounts that outlived their database. Exits with 1 if any table isn't shared, any orphan is found, any identity isn't recorded, or any MySQL credential is missing or empty. On PostgreSQL it also warns, without failing, when the tenant connections' role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database: see [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do). See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases) |

## Options

| Option | Commands | Meaning |
|---|---|---|
| `--tenant=KEY` | `tenants:list`, `tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:create-database` | Only this tenant, by key |
| `--chunk=COUNT` | The same five | How many tenants to read at a time. Default 100 |
| `--tenant=KEY`, `--all` | `tenants:record-identity` | One tenant, or every tenant; one is required. `--chunk` applies too |
| `--migrate` | `tenants:create-database` | Run tenant migrations after creating each database, or on databases that already exist |
| `--tenant=KEY` | `tenants:drop-database` | Required. The tenant whose database to drop |
| `--force` | `tenants:drop-database` | Confirm dropping the database. Nothing is dropped without it |
| `--orphan` | `tenants:drop-database` | Drop the database of a key that no tenant has any more. Refused for a known tenant |

`tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:record-identity`, `tenants:down`, `tenants:up`, `tenants:migrate-fresh`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Console success and info messages go to standard error, so a script that checks `tenants:doctor` output must capture `2>&1`.

`tenants:run` (running another command for each tenant) is deferred to 0.2: the framework has no public in-process API to run one command from another.
