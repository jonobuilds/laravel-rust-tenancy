# Console commands

## Introduction

The package's commands manage tenants from the terminal: creating and migrating their databases, taking them down for maintenance, rotating their database passwords, backing them up, and checking that everything is where it should be. They're all `tenants:*` commands, except `tenancy:install`, which sets a new application up, and `make:tenant-migration`.

```bash
cargo run -- tenants:create-database --tenant=acme --migrate
cargo run -- tenants:migrate
cargo run -- tenants:doctor
```

Most commands walk tenants: they read them from the application's `Teams` finder one chunk at a time, work on one tenant at a time, carry on past a tenant that fails, print a summary, and exit with `1` if any tenant failed. They run the same code as `Tenants::resume_provisioning` (with `IfReady::Migrate`) and `Tenants::deprovision`: see [Creating and removing tenants](/database/creating-and-removing-tenants).

This page lists every command, grouped by what you're doing, with every option. [Output for scripts](#output-for-scripts) describes the JSON that `tenants:list` and `tenants:usage` print.

## What the commands need {#what-the-commands-need}

- **A driver feature** (`postgres`, on by default, `mysql` or `sqlite`). Without one, `TenancyServiceProvider` registers only `tenants:run`, `tenants:sync` and the scheduled-deletion commands.
- **The application's finder, with enumeration** (`TenantFinder::chunk`, which `tenant_finder!` writes). The commands work on tenants the finder knows.
- **The tenant migrations**, for `tenants:migrate` and `tenants:migrate:status`. See [Migrations](/database/migrations).

**Many commands only run in database-per-tenant mode**: `tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:record-identity`, `tenants:create-database`, `tenants:migrate-fresh`, `tenants:drop-database`, `tenants:down`, `tenants:up`, `tenants:db-users`, `tenants:backup`, `tenants:restore`, the `tenants:pending-*` commands and the `tenants:server-*` commands. In single-database mode they fail with `RequiresDatabaseMode`, which names the mode, rather than run tenant migrations on the shared database. Migrate a single-database application with the framework's own `migrate`.

Console success and info messages go to standard error, so a script that checks `tenants:doctor` output must capture `2>&1`.

## Options

Most commands that walk tenants share these options:

| Option | Meaning |
|---|---|
| `--tenant=KEY` | Only this tenant, by key. Repeat it for several. Every tenant without it |
| `--skip-tenant=KEY` | Leave this tenant out, by key. Repeat it for several. Can't be combined with `--tenant` |
| `--chunk=COUNT` | How many tenants to read at a time. Default 100 |

A key the finder doesn't know is an error, for `--skip-tenant` too, and no tenant is touched. So a misspelt key never runs the command for the tenant you meant to leave out.

They apply to `tenants:list`, `tenants:usage`, `tenants:migrate`, `tenants:migrate:status`, `tenants:mark-ready`, `tenants:record-identity`, `tenants:create-database`, `tenants:seed`, `tenants:migrate-fresh`, `tenants:down`, `tenants:up` and `tenants:db-users`.

`tenants:run` and `tenants:backup` take them as well, with one difference: a `--tenant` the finder doesn't know is reported as failed, and the others still run. `tenants:migrate --rolling` takes `--skip-tenant` and `--chunk`. `tenants:sync` takes only `--tenant`, which can be repeated.

Your own commands can take the same options: see [Choosing tenants in your own commands](/features/running-commands#selection).

`tenants:drop-database`, `tenants:restore` and the scheduled-deletion commands take exactly one `--tenant`, and require it.

The other options are listed with their commands below.

## Setting up an application {#setting-up}

| Command | What it does |
|---|---|
| `tenancy:install [--model=NAME] [--finder=NAME] [--table=TABLE] [--key=COLUMN] [--single-database] [--prefix=PREFIX] [--central-domain=HOST]... [--dry-run]` | Write `src/tenancy.rs` and the tenants' central migration into a new application. Registered by `install::Installer`, not by `TenancyServiceProvider`. Never overwrites a file |

| Option | Default | Meaning |
|---|---|---|
| `--model=NAME` | `Team` | The tenant model's name |
| `--finder=NAME` | the model's name with an `s` | The finder's name. Must differ from the model's |
| `--table=TABLE` | the model's name in snake case with an `s` | The tenants' central table |
| `--key=COLUMN` | `slug` | The column that holds each tenant's key. Not `id`, `name` or `database_identity` |
| `--single-database` | off | Single-database mode |
| `--prefix=PREFIX` | `tenant_` | The tenant databases' prefix, in database-per-tenant mode. `TENANCY_DATABASE_PREFIX` overrides it at run time |
| `--central-domain=HOST` | `localhost` | A host that serves the central application. Repeat for more. `TENANCY_CENTRAL_DOMAINS` overrides them at run time |
| `--dry-run` | off | Print what it would write, and write nothing |

What it writes, the checks on each name, and what to do next are in [Installation](/guide/installation#or-let-tenancy-install-write-the-setup).

## Listing tenants {#listing-tenants}

| Command | What it does |
|---|---|
| `tenants:list [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--json]` | Each tenant's key, connection, [server](/database/database-servers) (`default` or its registered name), database and whether the database exists there. A server that can't be asked is reported for its tenants, the rest are still listed, and the command exits with `1`. In single-database mode, the key and connection only. `--json` prints a JSON array for scripts: see [Output for scripts](#output-for-scripts) |
| `tenants:usage [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--disk=NAME]... [--json]` | Each tenant's database size (database-per-tenant mode), measured on the tenant's [server](/database/database-servers), and, for each disk named, how many files the tenant has there and their size. An unknown disk is refused before any tenant is read. A tenant that can't be measured is reported and the rest go on; exits with `1` if any failed. See [Output for scripts](#output-for-scripts) |

## Creating and migrating tenant databases {#creating-and-migrating}

| Command | What it does |
|---|---|
| `make:tenant-migration NAME [--create=TABLE \| --table=TABLE]` | Write a tenant migration to `database/tenant_migrations`, and print the lines that [register it](/database/migrations#writing-a-tenant-migration). `--create` starts it with a new table and `--table` with a change to one; without either, the name decides (`create_projects_table`, `add_status_to_projects_table`). Never overwrites a file |
| `tenants:create-database [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--migrate]` | Create missing tenant databases, skipping existing ones. With `--migrate` (run tenant migrations after creating each database, or on databases that already exist), provision each tenant: migrate it and mark it ready. Without it, the tenants stay [not ready](/database/creating-and-removing-tenants#not-ready-tenants). Safe to run again after a partial failure: databases that exist are skipped, and migrations that ran are skipped |
| `tenants:migrate [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--concurrency=COUNT]` | Run pending tenant migrations, one tenant at a time or up to `--concurrency` at once, and mark each tenant ready when its run finishes. It continues past failures, prints a summary, and exits with `1` if any tenant failed |
| `tenants:migrate --rolling [--canary=COUNT \| --canary-tenant=KEY...] [--batch=COUNT] [--batch-pause=SECONDS] [--skip-tenant=KEY]... [--chunk=COUNT]` | Start a [rolling migration](/database/rolling-migrations): a workflow run, worked by the queue workers, that migrates the canary batch (1 tenant by default; `--canary=0` for none), stops if any canary fails, then migrates the rest `--batch` at a time (default 10), waiting `--batch-pause` seconds (default 0) between batches. Failed tenants are recorded and skipped. Refused, with exit code `1`, while another rollout is unfinished |
| `tenants:migrate --status [--json]` | The latest rollout's state, how many tenants are done, failed and remaining, and each failed tenant's error. `--json` prints one JSON object (`null` when no rollout has run) |
| `tenants:migrate --pause`, `--resume`, `--cancel` | Pause the running rollout, or cancel it, before its next batch; resume a paused one. Exit code `1` when no rollout is running |
| `tenants:migrate --retry-failed [--batch=COUNT] [--batch-pause=SECONDS]` | Start a rollout, with no canary, of only the latest rollout's failed tenants, once it has finished. On MySQL, a tenant with a partially applied migration is skipped and reported as needing repair, and the command exits with `1` |
| `tenants:migrate:status [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT]` | Each tenant migration's batch, `Pending`, or on MySQL `Partially applied` |
| `tenants:mark-ready [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT]` | Give each fully migrated tenant database a `ready` marker, with an identity, after checking every registered tenant migration is recorded as applied; report and skip the rest, for `tenants:migrate`. For databases made outside `Tenants::provision`, such as one restored from a backup, and once after upgrading from a release before markers existed (see the [upgrade guide](/project/upgrade-guide)). Exits with `1` if any tenant was skipped |
| `tenants:record-identity --tenant=KEY` or `--all` `[--chunk=COUNT] [--dry-run]` | Store the identity of each selected tenant's existing, ready database on its row. **It adopts the database for the tenant**: see [below](#tenants-record-identity) |
| `tenants:schema-dump --tenant=KEY [--path=PATH]` | Write the tenant's tables, without their rows, to `database/schema/tenant-schema.sql` or `PATH`, for [new tenants to start from](/database/migrations#schema-dumps). Every registered tenant migration must have run on it. On PostgreSQL it runs `pg_dump` |
| `tenants:seed [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--seeder=NAME] [--force]` | Run the registered [tenant seeders](/database/seeding-and-fresh) in each selected tenant, inside its scope. `--seeder` runs only the seeder registered with that name, and an unknown name fails before any tenant is touched. `--force` is required in production. Runs in both modes |
| `tenants:migrate-fresh [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] --force [--production] [--seed]` | Drop, recreate and migrate each selected tenant's database, mark it ready, then with `--seed` run the registered tenant seeders. **Everything in the tenant's database is lost**; files on disks are kept. Refuses without `--force`, outside the `local` and `testing` environments without `--production`, the central and template databases, and a database that isn't the tenant's own. See [Starting over](/database/seeding-and-fresh#starting-over-tenants-migrate-fresh) |

### `tenants:record-identity` {#tenants-record-identity}

For tenants that [store their database identity](/database/database-identity): it stores the identity of each selected tenant's existing, ready database on its row, where none is stored. A stored identity that differs is reported and left alone.

**It adopts the database for the tenant**, trusting that the database is the tenant's. Run it once when you start storing identities for existing tenants, after `tenants:doctor` finds no orphan. See [Recording identities for existing tenants](/database/database-identity#upgrading-existing-tenants).

- One of `--tenant=KEY` and `--all` is required. `--chunk` and `--skip-tenant` apply to `--all`.
- Each line says whether it recorded the identity the marker already carried, wrote a new one (a marker without one), or refused and why.
- `--dry-run` prints the same for each tenant and changes nothing.
- It exits with `1` if any tenant failed (or, with `--dry-run`, would be refused).

## Removing tenants {#removing-tenants}

| Command | What it does |
|---|---|
| `tenants:drop-database --tenant=KEY --force [--orphan [--schema]]` | Drop one tenant's database. `--tenant` is required, and nothing is dropped without `--force`. The finder must know the key; for a prefixed database whose tenant is gone, pass `--orphan` (refused for a known tenant), and `--schema` as well for a [schema](/database/tenant-schemas#orphaned-schemas) left in the central database. The central and template connections' databases are never dropped. A database it can't show is the tenant's is refused with `DatabaseNotOwned`. Deletes the tenant's directory on the disks in `delete_storage_on_deprovision` |
| `tenants:drop-databases [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] --force` | Drop every selected tenant's database, and its files on the disks in `delete_storage_on_deprovision`, and keep the tenants' rows, before `migrate:fresh`: see [Starting the whole application over](/database/seeding-and-fresh#starting-the-application-over). Without `--force` it lists them, drops nothing and exits with `1` |
| `migrate:fresh [--keep-tenants] …` | Only with [`migrate_fresh_drops_tenants`](/database/seeding-and-fresh#migrate-fresh-drops-tenants): the framework's command and its options, which also drops every tenant's database, and every pending one, first. `--keep-tenants` leaves them |

### Scheduled deletion <Badge type="warning" text="Experimental" /> {#scheduled-deletion}

These commands are experimental: they drop tenant databases and accounts unattended, from the scheduler, and haven't had an independent review. See [Scheduled deletion](/features/scheduled-deletion).

| Command | What it does |
|---|---|
| `tenants:schedule-deletion --tenant=KEY [--days=N] [--hours=N]` | Schedule the tenant's deletion after the grace period: `--days` and `--hours` are added together, and both default to `0`, which makes it due at once |
| `tenants:cancel-deletion --tenant=KEY` | Cancel a scheduled deletion that no run has claimed yet (otherwise `DeletionInProgress`) |
| `tenants:delete-due [--dry-run]` | Deprovision each due tenant (in database-per-tenant mode), call the application's `TenantDeletions` handler, and forget the deletion; a failed step is retried after the claim timeout. Without a registered `TenantDeletions` handler it deletes nothing and exits with `1`. `--dry-run` lists the due tenants and deletes nothing. Exits with `1` if any failed. Run it from the scheduler |
| `tenants:delete --tenant=KEY --force [--resume]` | Delete one tenant now, as `tenants:delete-due` does one that's due. `--resume` goes on with a deletion that started and stopped. Nothing is deleted without `--force` |

## Running your own commands for tenants {#running-your-own-commands}

| Command | What it does |
|---|---|
| `tenants:run COMMAND [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--stop-on-failure] [-- ARGS...]` | Run one of the application's own commands, registered with `TenantCommands`, in each selected tenant's scope, one tenant at a time. The command's own arguments go after `--`, and are parsed once, before any tenant. Refuses unregistered commands and the package's `tenants:*` commands. A tenant whose scope can't be entered, such as one that isn't ready, is reported as failed. Continues past a failing tenant unless `--stop-on-failure`, and exits with `1` if any failed. See [Running a command for every tenant](/features/running-commands#running-a-command-for-every-tenant) |

`tenants:run` runs only commands registered with `TenantCommands`: the framework has no public API for one command to run any other, so the package keeps its own list of the commands it may run, and runs each in this process. See [Running code as a tenant](/features/running-commands).

## Maintenance mode {#maintenance}

| Command | What it does |
|---|---|
| `tenants:down [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--message=TEXT] [--retry=SECONDS]` | Put tenants into [maintenance](/features/maintenance): requests get `503` (`TenantInMaintenance`) before tenant code runs, and their queued jobs are released. Every tenant without `--tenant`. `--message` is for operators: it's kept with the state and logged with the error. `--retry` is how many seconds clients should wait, and released jobs wait before they're tried again (60 when it's unset) |
| `tenants:up [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT]` | Bring tenants out of maintenance |

## Per-tenant database accounts {#per-tenant-database-accounts}

| Command | What it does |
|---|---|
| `tenants:db-users [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT] [--rotate [--repair] \| --discard-old] [--dry-run]` | Create, repair or rotate each tenant's own database account: see [below](#tenants-db-users) |

### `tenants:db-users` {#tenants-db-users}

It works with `tenant_database_users`, and for tenants on a [registered server](/database/database-servers), which have accounts whatever that setting says: on MySQL, [a user per tenant](/database/mysql#a-mysql-user-per-tenant); on PostgreSQL, [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant). With neither, it says so and exits with `1`.

**Without options**, it creates a tenant's account where it has none. On PostgreSQL, a tenant that has roles is granted what its database holds again, and a tenant's missing roles are made again. It also first revokes `PUBLIC`'s `CONNECT` on the central database when the admin account owns it, or prints the statement for its owner to run.

**`--rotate`** gives each account a new password, logged in with before it's stored, keeping the previous one working. A rotation that fails leaves the stored password working. When the server rejects the stored password, or can't be asked, `--rotate` refuses and changes nothing.

**`--rotate --repair`** is for a stored password the server rejects: the tenant changed it (PostgreSQL), or the package locked the account (MySQL). It discards the stored password and gives the account a new one; on PostgreSQL the old login role's sessions are ended. `--repair` refuses when the stored password still logs in, and any other failure changes nothing.

**`--discard-old`** stops the previous password working. It can't be combined with `--rotate`.

**`--dry-run`** says what it would do for each tenant (grants, revokes, roles it would make again, the rotation and whether it's a repair, and what would fail) and changes nothing.

Each tenant's changes are made under its lock, and end by logging in with what's stored. It exits with `1` if any tenant failed. See [Rotating passwords](/database/postgresql#rotating-passwords).

## Backing up and restoring {#backups}

| Command | What it does |
|---|---|
| `tenants:backup --to=DIR [--tenant=KEY \| --skip-tenant=KEY]... [--chunk=COUNT]` | Back up each selected tenant's database to `DIR/{key}.pgdump`, `.sql` or `.sqlite`, readable by its owner only, with a manifest encrypted with the application key beside it. `DIR` is created, readable by its owner only, if it doesn't exist. Never overwrites a backup. Continues past a failing tenant, and exits with `1` if any failed. See [Backing up and restoring tenants](/features/backups) |
| `tenants:restore --tenant=KEY --from=FILE --force [--production]` <Badge type="warning" text="Experimental" /> | Replace one tenant's database with a backup `tenants:backup` made: see [below](#tenants-restore) |

### `tenants:restore` <Badge type="warning" text="Experimental" /> {#tenants-restore}

It's experimental because it drops and recreates the tenant's database, and hasn't had an independent review.

It replaces one tenant's database with a backup `tenants:backup` made, after checking the backup's manifest (`FILE.manifest`, beside it) decrypts with this application's key and matches the tenant, the driver and the file.

- It refuses without `--force`, outside the `local` and `testing` environments without `--production`, and for a protected database.
- With an account per tenant (`tenant_database_users`, or a registered server), it holds the tenant's lock from before the drop, and grants the restored database to the tenant's account with a grant run's checks.
- It doesn't take the tenant down itself: run `tenants:down` first.

See [Restoring a tenant](/features/backups#restoring-a-tenant).

## Pending databases {#pending-databases}

[Pending databases](/database/pending-databases) work in database-per-tenant mode, on every driver.

| Command | What it does |
|---|---|
| `tenants:pending-create COUNT` or `--fill` | Make pending databases ahead of time, under the pool's lock: `COUNT` of them, or with `--fill` as many as `pending_pool_size` lacks. One of the two is required. With the pool off, `--fill` does nothing and succeeds (`pending::schedule_top_up` schedules it). Each is created, closed to `PUBLIC` with a role per tenant, marked `pending`, migrated outside any tenant scope and checked. Fails, making none, when a tenant migration needs a tenant |
| `tenants:pending-clear [--stale=MINUTES] [--unrecorded]` | Drop every pending database not being claimed. `--stale` also clears claims that started more than `MINUTES` ago and never finished, saying what to do for each tenant. `--unrecorded` also drops databases under the pending prefix that no row records, when their marker says `pending`; anything else under the prefix is left and reported, and the command exits with `1` |
| `tenants:pending-list` | Each pending database with its state (`creating`, `available`, `claiming`), when it was made and what's wrong with it, then a count per state |

## Database servers {#database-servers}

[Database servers](/database/database-servers) work on PostgreSQL and MySQL only.

| Command | What it does |
|---|---|
| `tenants:server-add NAME --host=HOST --port=PORT --username=USER [--admin-database=DB] [--password-env=VAR] [--insecure-plaintext] [--insecure-shared-admin-account] [--insecure-superuser-admin-account]` | Register a server tenants may name: connect as its admin account, check it, record its fingerprint. See [below](#tenants-server-add) |
| `tenants:server-list` | List registered servers: address, admin account, whether TLS is required, whether tenants have accounts of their own, and accepted fingerprints |
| `tenants:server-check [NAME]` | Reach each registered server (or only `NAME`) as its admin account and check its fingerprint; warn about servers without tenant accounts or TLS. Exits with `1` if any check fails |
| `tenants:server-trust NAME` | Accept the fingerprint the server reports now, after a failover or major upgrade you made on purpose |
| `tenants:server-remove NAME` | Remove a registered server. Walks every tenant, and refuses while any names it or any tenant account is recorded on it |

### `tenants:server-add` {#tenants-server-add}

| Option | Meaning |
|---|---|
| `NAME` | The name tenants give in `Tenant::database_server`: lowercase letters, digits and `_`, at most 32 characters |
| `--host=HOST`, `--port=PORT` | The server's host name or address, and port |
| `--username=USER` | The admin account, which creates and drops tenant databases and accounts there |
| `--admin-database=DB` | The database the admin account connects to: `postgres` on PostgreSQL and `information_schema` on MySQL by default |
| `--password-env=VAR` | Read the admin password from this environment variable instead of prompting. The password is never an argument |
| `--insecure-plaintext` | Reach the server without TLS even off loopback: passwords and tenant data cross the network in clear text |
| `--insecure-shared-admin-account` | Let tenants there connect as the admin account, with no account per tenant, so every tenant on the server could reach every other's database. Needed for PostgreSQL before 16, or an admin account without `CREATEROLE` |
| `--insecure-superuser-admin-account` | Accept an admin account that is a superuser (on MySQL, one with `SUPER`, `SYSTEM_USER`, a definer privilege, or a data privilege on `*.*`). It owns what tenant migrations create, so a routine, view or trigger a migration makes runs with rights over the whole server. See [Not a superuser](/database/database-servers#not-a-superuser) |

It refuses the central or template connection's server, and a PostgreSQL server that can't hold a role per tenant unless it's given `--insecure-shared-admin-account`.

## Syncing central rows <Badge type="warning" text="Experimental" /> {#syncing}

This command is experimental: it writes into every tenant that holds a copy, and hasn't had an independent review.

| Command | What it does |
|---|---|
| `tenants:sync [--resource=NAME]... [--tenant=KEY]...` | Push every recorded copy of the resources registered with `SyncedResources` again, each in its tenant's scope: every registered resource and every tenant, or only those named (repeat either option for several). Refuses a resource that isn't registered. Continues past a failing copy, and exits with `1` if any failed. See [Syncing central rows into tenants](/features/resource-syncing) |

## Diagnosing problems {#diagnosing}

| Command | What it does |
|---|---|
| `tenants:doctor [--revoke-admin-memberships]` | Check tenant tables, orphaned databases, identities, per-tenant accounts, pending databases and registered servers: see [below](#tenants-doctor) |

### `tenants:doctor` {#tenants-doctor}

It lists every declared tenant table that also exists in the central database, and says whether it's in `shared_tables`. With [row-level security](/database/row-level-security) on, it checks the tenants' role and every table's policies. In database-per-tenant mode it also lists:

- **Orphaned databases**: every database under the tenant prefix (on SQLite, every file in the directory) whose key has no tenant the `Teams` finder knows. On PostgreSQL also every [schema](/database/tenant-schemas#orphaned-schemas) under the prefix in the central database that no tenant has. See [Orphaned databases](/database/creating-and-removing-tenants#orphaned-databases).
- Tenants that [track their database identity](/database/database-identity) but have none recorded while their database exists, each with the `tenants:record-identity` command to run.
- With [per-tenant MySQL users](/database/mysql#a-mysql-user-per-tenant): tenants whose account has no stored credential, an empty one, or accepts an empty password, accounts that outlived their database or a removal, and triggers that weren't [made again](/database/mysql#how-definers-are-changed).
- With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant): tenants whose stored credential is missing or doesn't log in, tenant roles that can read too little or own something, roles that outlived their tenant, settings tenant roles gave themselves, and memberships the admin account still holds in a tenant role (`--revoke-admin-memberships` revokes them; only a crash between granting and revoking one leaves them). As a warning, every database a tenant role can connect to besides its own, with the statement to close the central one.
- With the [pending pool](/database/pending-databases) on: pending databases by state, with warnings for rows whose database is missing, databases built with stale migrations, and databases under the pending prefix that no row records. A pending database is never called an orphan.
- With [database servers](/database/database-servers) registered: it runs `tenants:server-check`, and the orphan, credential and leftover-account checks on each server.

On PostgreSQL without a role per tenant it also warns, without failing, when the tenant connections' role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database: see [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do).

It exits with `1` if any table isn't shared, any orphan is found, any identity isn't recorded, any MySQL or PostgreSQL credential is missing or doesn't work, or any of those PostgreSQL problems is found.

## Output for scripts

`tenants:list --json` prints one JSON array on standard output and nothing else there (messages and errors go to standard error), an object per tenant in key order:

```json
[
  {"key": "acme", "connection": "tenant_acme", "server": null, "database": "tenant_acme", "database_exists": true, "error": null},
  {"key": "globex", "connection": "tenant_globex", "server": "eu-1", "database": "tenant_globex", "database_exists": true, "error": null}
]
```

`server` is the [registered server](/database/database-servers) the tenant's database is on, or `null` for the default server (a registered server may be named `default`, so the JSON doesn't use that name for it). Whether the database exists is asked of that server; if that fails, `database_exists` is `null`, `error` says why, the other tenants are still listed, and the command exits with `1`. In single-database mode `server`, `database` and `database_exists` are `null`: a tenant has no database of its own. No tenants prints `[]`. `--tenant` and `--chunk` apply as for the table.

`tenants:usage --json` prints the same kind of array, with each tenant's sizes in bytes:

```json
[
  {"key": "acme", "server": null, "database": "tenant_acme", "database_bytes": 7655939,
   "storage": {"local": {"files": 1, "bytes": 52}}, "error": null}
]
```

- **`server`** is the [registered server](/database/database-servers) the database is measured on, or `null` for the default server and in single-database mode, as for `tenants:list`.
- **`database_bytes`** is PostgreSQL's `pg_database_size`; on MySQL, the tables' and indexes' sizes as `information_schema.TABLES` estimates them, which the server caches for `information_schema_stats_expiry` (a day by default), so recent writes may not show; on SQLite, the database file and its write-ahead log. `null` when the database doesn't exist, and in single-database mode, where `database` is `null` too.
- **`storage`** has an entry per `--disk`, counting every file under the tenant's [storage prefix](/features/storage). It reads each file's size, which on a remote disk is a request per file: name only the disks you need. Without `--disk` it's `{}`.
- **`error`** says why a tenant couldn't be measured; the command then exits with `1`. What was measured before the failure is still in the object.
