# Backups and restores {#backing-up-and-restoring-tenants}

## Introduction

`tenants:backup` writes a backup of each tenant's database to a directory: one private file per tenant, with an encrypted manifest beside it. `tenants:restore` replaces one tenant's database with a backup that `tenants:backup` made.

You'd use them to keep per-tenant backups you can restore one tenant at a time, say after a customer deletes something they shouldn't have, without touching any other tenant.

Both work in database-per-tenant mode, on PostgreSQL, MySQL and SQLite. In single-database mode every tenant's rows share one database: back that database up with your usual tools. These commands refuse to run there.

## Backing up tenants {#backing-up-tenants}

```bash
cargo run -- tenants:backup --to=/var/backups/tenants/2026-12-04                   # every tenant
cargo run -- tenants:backup --to=/var/backups/tenants/2026-12-04 --tenant=acme     # one tenant (repeat for more)
```

Each tenant gets one file, named after its key, with a manifest, `{file}.manifest`, beside it: `acme.pgdump` and `acme.pgdump.manifest` on PostgreSQL.

- **Backups are never overwritten.** A tenant whose file or manifest already exists in the directory fails. Use a new directory for each run, for example one named by date.
- **The files hold the tenant's data.** Each is readable by its owner only (`0600`) from the first byte, and the directory is created with `0700` if it doesn't exist. Keep backups as carefully as you keep the database.
- **A failing tenant doesn't stop the others.** The command prints a line for each tenant and a summary on stderr. It exits with 1 if any tenant failed.
- **Only the tenant's own database is backed up.** The database under the tenant's name, on the server the tenant names, must carry the identity stored for the tenant. A database that doesn't, or has no marker, is refused with `DatabaseNotOwned`, and nothing is read.

A tenant on a [registered database server](/database/database-servers) is backed up from that server, and restored to it.

### What a backup is {#what-a-backup-is}

| Driver | File | Made with |
|---|---|---|
| PostgreSQL | `{key}.pgdump` | `pg_dump --format=custom --no-owner --no-privileges` |
| MySQL | `{key}.sql` | `mysqldump --single-transaction --routines --triggers --set-gtid-purged=OFF`, with the provisioning marker table last; with per-tenant users, logged in as the tenant's own account (see [Per-tenant accounts](#per-tenant-accounts)) |
| SQLite | `{key}.sqlite` | `VACUUM INTO`, a consistent copy made from a read-only connection |

The manifest records the tenant's key, the driver, the file's size and SHA-256, the [database identity](/database/database-identity) the backed-up database carried, and the registered server it was on. It's encrypted with the application's key (`APP_KEY`).

A backup includes the tenant's provisioning marker and its database identity, so a restored database is recognised as the tenant's own.

## Restoring a tenant {#restoring-a-tenant}

```bash
cargo run -- tenants:down --tenant=acme --message="Restoring a backup"
cargo run -- tenants:restore --tenant=acme --from=/var/backups/tenants/2026-12-04/acme.pgdump --force
# Check the restored data, then:
cargo run -- tenants:up --tenant=acme
```

`--force` is required. Outside the `local` and `testing` environments, `--production` is needed too.

::: warning Take the tenant down first.
A tenant that's up is served the restored data the moment the restore finishes, before you've checked it. Put it into [maintenance](/features/maintenance) with `tenants:down` first: it stays down after the restore until you run `tenants:up`.
:::

The restore checks everything it can before it changes anything: that the manifest was made by this application, for this tenant and driver, that the file is unaltered, and that the backup is of the tenant's database as it is now. One tenant's backup is never restored into another tenant. The full list is under [What a restore checks](#what-a-restore-checks).

**The tenant keeps the maintenance state it had before the restore**, not the one in the backup. A tenant that was down stays down, and one that was up stays up, also when a restore stops half way and you run it again.

**Copies of [synced rows](/features/resource-syncing) are as they were in the backup.** Run `tenants:sync --tenant=acme` before `tenants:up` to bring them up to date. A copy detached since the backup comes back with no record of it, so delete it by hand.

### When a restore fails {#when-a-restore-fails}

- **On PostgreSQL and SQLite, a failed load changes nothing.** The tenant's database is left as it was, and still served.
- **On MySQL, a failed load leaves the tenant's database partly restored**, and its requests are refused as not ready. Run the restore again: it finishes the job. That also works if the new database is still empty.
- **If the connection is lost while the old database is dropped**, the restore fails without loading anything over it. The database is as it was, or gone. Run the restore again. On PostgreSQL the error also names the copy the backup was loaded into, which the next restore of the tenant drops.
- **If the tenant's drop lock is lost after the old database was dropped**, the restore takes it again and looks at the tenant's row. If the tenant was removed or made again meanwhile, or the lock can't be taken, the restore stops and says that another command may have changed the tenant. Check the tenant before you run the restore again. For a tenant that stores no database identity, it always stops here: nothing would show that the tenant was removed.

A check that fails before the load changes nothing on any driver.

### Old backups {#old-backups}

A backup taken before the tenant's database was replaced (deprovisioned and provisioned again) is refused. So is a backup from an older manifest format, which records no identity, for a tenant that stores one: take a new backup after upgrading. See the [upgrade guide](/project/upgrade-guide).

### Per-tenant database accounts {#restoring-with-per-tenant-accounts}

With `tenant_database_users` on ([a user per tenant on MySQL](/database/mysql#a-mysql-user-per-tenant), [a role per tenant on PostgreSQL](/database/postgresql#a-postgresql-role-per-tenant)), and for every tenant on a registered server, `tenants:restore` grants the restored database to the tenant's own account, as `tenants:db-users` does. It refuses a backup that would give the tenant something unsafe, such as an unpinned [`SECURITY DEFINER` routine](/database/postgresql#functions-that-run-as-the-admin-account). See [Per-tenant accounts](#per-tenant-accounts) for what it checks.

## Installing the client tools {#the-client-tools}

PostgreSQL needs `pg_dump` and `pg_restore`. MySQL needs `mysqldump` and `mysql`. SQLite needs nothing.

By default the tools are looked up on the `PATH`. For PostgreSQL, use tools from the server's major version or newer: `pg_dump` refuses a newer server. To use other paths, set `BackupTools` as a configuration section:

```rust
use laravel_rust_tenancy::backup::BackupTools;

laravel::Application::configure().with_config(|config, _env| {
    config.set(BackupTools {
        pg_dump: "/usr/lib/postgresql/18/bin/pg_dump".into(),
        pg_restore: "/usr/lib/postgresql/18/bin/pg_restore".into(),
        ..BackupTools::default()
    });
});
```

The tools log in as the [template connection](/reference/configuration)'s account, from its URL, so the template connection must be defined by a URL. **The password is never passed as an argument**, so it doesn't appear in the process list: see [How the tools log in](#how-the-tools-log-in).

## Under the hood

### How a backup file is written {#how-a-backup-file-is-written}

Each file is created new and readable by its owner only (`0600`), under a random name, before the dump tool writes a byte to it, then renamed into place. So it's private from the first byte, also in a directory that already exists and others can enter.

### What a restore checks {#what-a-restore-checks}

`tenants:restore` checks everything it can before it changes anything, and a failure after that point is put right by running it again:

- `--force` is given. Outside the `local` and `testing` environments, `--production` is needed too.
- The tenant exists, and its database isn't one the configuration protects, such as the central database.
- The manifest decrypts with this application's key. A manifest made by another application, or edited, is refused.
- The manifest names this tenant and this driver. One tenant's backup is never restored into another tenant.
- The file's size and SHA-256 match the manifest. An altered or truncated file is refused.
- The tenant's live database, if it exists, is its own: its marker carries the identity stored for the tenant (`DatabaseNotOwned` otherwise).
- **The backup is of the tenant's database as it is now**: the manifest's identity is the one stored for the tenant, and its server the one the tenant names. A backup taken before the tenant's database was replaced is refused, so it can't drop the tenant's current data and then be refused. So is a backup whose manifest records no identity, from an older manifest format, for a tenant that stores one. A tenant whose application doesn't track identities is checked by server only.
- **On MySQL, who can load the dump.** Every `DEFINER` its views, routines and triggers name must be one account that can make them here: the tenant's own (with per-tenant users), which then loads it, or the admin account, which then loads it and whose objects the grant step makes the tenant's own. A dump with any other definer is refused. With per-tenant users, the tenant's stored password must log in.

### How a restore loads the backup {#how-a-restore-loads-the-backup}

- **PostgreSQL** loads it into a scratch database first (under the prefix, a name no tenant key gives, and a new one each time), with `pg_restore --single-transaction --exit-on-error`, and checks the loaded marker is `ready` with the tenant's identity. Only then does it drop the tenant's database and rename the scratch one into its place. A failed load leaves the tenant's database as it was, and still served. A restore that's killed, or loses its connection, leaves its scratch database. The tenant's next restore drops it, and so does removing the tenant.
- **MySQL** can't rename a database, so it drops the tenant's database, creates it again with a `provisioning` marker carrying the tenant's identity, and loads the dump with the `mysql` client, one table at a time. The dump's own marker is loaded last, into a table beside it (`tenant_provisioning_loaded`), and once everything is in, one `RENAME TABLE` puts it in place. So the database always has a marker that says whose it is. If the load fails, the database is partly loaded and marked `provisioning`: requests for the tenant are refused as not ready, and running the restore again finishes it. While it works, the tenant's maintenance state is kept in a small database of its own, under the prefix and with a name no tenant key gives (`tenant_Restore_` and a digest). It's dropped once the restore is done. If the restore stops, `tenants:doctor` lists it, and the tenant's next restore or its removal drops it.
- **SQLite** copies the file beside the tenant's file, under a random name, and renames it over it. A failed copy leaves the tenant's file as it was.

While the tenant's database is dropped and loaded, requests for it are refused as not ready. The restore writes the tenant's maintenance state into what it loaded before that takes the database's place, so a tenant that was down is never up in between.

A restore holds the tenant's [drop lock](/database/creating-and-removing-tenants#the-drop-lock) from its first check to its end. A second restore of the tenant, a deprovision or a `tenants:migrate-fresh` waits for it, at most `migration_lock_timeout`, and then fails having changed nothing.

On MySQL the `mysql` client holds a second lock while it loads, and refuses to start if the restore has lost the first one. So if a restore dies and leaves its client running, the tenant's next restore waits for that client too.

Finally the restore enters the tenant, as a request would. The restored database must carry the identity stored for the tenant, or the restore fails.

### Per-tenant accounts {#per-tenant-accounts}

With `tenant_database_users` on, `tenants:restore` grants the restored database to the tenant's own account, as `tenants:db-users` does:

- **Under the tenant's lock.** It takes the tenant's row in the central `tenant_database_user_locks` table before anything is dropped, and holds it until the grant is done, so no rotation, `tenants:db-users` or deprovisioning for the tenant runs in between. If another process holds it past `migration_lock_timeout`, the restore fails having dropped nothing.
- **On PostgreSQL**, the scratch database is made closed to `PUBLIC` and the backup loaded into it; the forced drop of the tenant's database ends its login roles' sessions, as deprovisioning does, and the scratch database is renamed into its place. Then a grant run checks whatever the backup brought in. `EXECUTE` is taken from `PUBLIC` and the tenant's group on every routine first. Then a [`SECURITY DEFINER` routine](/database/postgresql#functions-that-run-as-the-admin-account) whose `search_path` isn't pinned, or an object another role owns, is refused, and nothing is granted. Otherwise the tenant's group gets what a grant run gives. A refused restore leaves the restored database closed to the tenant: fix what it names (pin the routine, say), then run `tenants:db-users --tenant=KEY`. A role missing from the server is made again first.
- **On MySQL**, the backup is taken as the tenant's own account, which is the definer of what its migrations made (they run as that account), so `mysqldump --routines` may read its stored routines; the admin account may not read a routine another account defined. An adopted tenant whose objects `tenants:db-users` hasn't made its own yet is backed up as the admin account. A restore loads the dump as the account its definers name (see [What a restore checks](#what-a-restore-checks)). Afterwards the tenant's user is granted the database again (its grant names the database, so it also outlived the drop), and its stored password is logged in with. A tenant with no user yet gets one. Any view, routine, trigger or event whose definer isn't the tenant's account, from a backup the admin account made, is made again with the tenant's account as definer, as `tenants:db-users` does ([who the definer is](/database/mysql#a-mysql-user-per-tenant)).

### Tenants on a registered server {#tenants-on-a-registered-server}

A tenant on a [registered database server](/database/database-servers) is backed up from that server, and restored to it, logging in as its admin account, with the TLS the server requires. Every tenant on a registered server has its own account there, so the restore grants it as above, whatever `tenant_database_users` says. The exception is a server registered with `--insecure-shared-admin-account`, whose tenants have none.

### How the tools log in {#how-the-tools-log-in}

The tools log in as the template connection's account, from its URL: the host or socket, port, user, password and TLS settings.

- PostgreSQL's password goes in the `PGPASSWORD` environment variable, and the tools run with `--no-password`.
- MySQL's password goes in an option file in a new directory only the current user can read, passed as `--defaults-extra-file` and deleted when the tool exits. Without a password the client runs with `--no-defaults`, so it doesn't read a password from your own option files either.
