# Console commands

The commands need a driver feature (`postgres`, on by default, `mysql` or `sqlite`), and the application must register its finder, with enumeration. `tenants:migrate` and `tenants:migrate:status` also need its tenant migrations. See [Migrations and console commands](/database/migrations). The commands run the same code as `Tenants::provision` and `Tenants::deprovision`: see [Creating and removing tenants](/database/creating-and-removing-tenants).

| Command | What it does |
|---|---|
| `tenants:list [--tenant=KEY]` | Each tenant's key, connection, database and whether the database exists |
| `tenants:migrate [--tenant=KEY]` | Run pending tenant migrations, one tenant at a time, and mark each tenant ready when its run finishes. It continues past failures, prints a summary, and exits with 1 if any tenant failed |
| `tenants:migrate:status [--tenant=KEY]` | Each tenant migration's batch, `Pending`, or on MySQL `Partially applied` |
| `tenants:create-database [--tenant=KEY] [--migrate]` | Create missing tenant databases, skipping existing ones. With `--migrate`, provision each tenant: migrate it and mark it ready. Without it, the tenants stay [not ready](/database/creating-and-removing-tenants#not-ready-tenants). Safe to re-run after a partial failure |
| `tenants:drop-database --tenant=KEY --force [--orphan]` | Drop one tenant's database. The finder must know the key; for a prefixed database whose tenant is gone, pass `--orphan` (refused for a known tenant). The central and template connections' databases are never dropped |
| `tenants:doctor` | List every declared tenant table that also exists in the central database, and say whether it's in `shared_tables`. Exits with 1 if any isn't |

## Options

| Option | Commands | Meaning |
|---|---|---|
| `--tenant=KEY` | `tenants:list`, `tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` | Only this tenant, by key |
| `--chunk=COUNT` | The same four | How many tenants to read at a time. Default 100 |
| `--migrate` | `tenants:create-database` | Run tenant migrations after creating each database, or on databases that already exist |
| `--tenant=KEY` | `tenants:drop-database` | Required. The tenant whose database to drop |
| `--force` | `tenants:drop-database` | Confirm dropping the database. Nothing is dropped without it |
| `--orphan` | `tenants:drop-database` | Drop the database of a key that no tenant has any more. Refused for a known tenant |

`tenants:migrate`, `tenants:migrate:status`, `tenants:create-database` and `tenants:drop-database` **only run in database-per-tenant mode**. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Console success and info messages go to standard error, so a script that checks `tenants:doctor` output must capture `2>&1`.

`tenants:run` (running another command for each tenant) is deferred to 0.2: the framework has no public in-process API to run one command from another.
