# Database servers

In database-per-tenant mode every tenant's database is on the template connection's server by default. A tenant can instead be on **another PostgreSQL or MySQL server**, registered by name: a bigger customer on a server of its own, or tenants spread over several servers.

A tenant names its server with `Tenant::database_server`:

```rust
impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }

    fn database_server(&self) -> Option<String> {
        // `None`: the default server, the template connection's.
        self.database_server.clone()
    }
}
```

The name is one the registry holds, never an address. A name the registry doesn't hold is refused with `ServerNotApproved`, so a tenant row can't point the application at a server nobody approved.

Database servers work with **PostgreSQL and MySQL** tenants. SQLite tenants have no server, so a tenant on SQLite that names one is refused, as is `tenants:server-add`. A registered server has the template's driver: a PostgreSQL template can't use a MySQL server, or the other way round.

## Setting it up

1. Register the central tables and run `migrate`. The registry is `servers::migrations()`. Tenant accounts are stored in `tenant_database_users`, from `mysql_users::migrations()`, which gains a `server` column:

   ```rust
   Application::configure()
       .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
       .with_migrations(laravel_rust_tenancy::servers::migrations())
   ```

2. Register each server with its **admin account**: the account that creates and drops tenant databases and accounts there.

   ```sh
   tenants:server-add big_customer --host=db2.internal --port=5432 --username=tenancy_admin
   ```

   The password is asked for at a prompt, or read from an environment variable with `--password-env=VAR`. It is never taken as an argument, so it stays out of shell history and process lists. It's stored encrypted with the application key, and it never appears in logs, events or errors.

3. Return the server's name from `Tenant::database_server` for the tenants that belong there, then provision them as usual.

## What the admin account is for

A server's admin account is used only by central code: provisioning, deprovisioning, `tenants:db-users`, `tenants:migrate` and the other console commands, and `tenants:doctor`. Tenant requests never connect as it, except on a server registered with `--insecure-shared-admin-account` (see below).

On PostgreSQL the admin account needs `CREATEDB` and `CREATEROLE`, and need not be a superuser. On MySQL it needs `CREATE`, `DROP` and the privileges it grants on the tenant databases, `WITH GRANT OPTION`, and `CREATE USER`. Grant the MySQL privileges on the tenant databases' names (``GRANT ALL ON `tenant\_%`.* TO … WITH GRANT OPTION``, for the default prefix), not on `*.*`.

### Not a superuser

**`tenants:server-add` refuses an admin account that is a superuser**, unless it's given `--insecure-superuser-admin-account`. On PostgreSQL the admin account runs tenant migrations, so it owns what they create: tables, and routines, views and triggers too. Those run with their owner's rights, and on MySQL with their definer's:

- **On PostgreSQL**, a `SECURITY DEFINER` routine or a view a migration makes runs as the admin account whoever calls it. A superuser's rights are the whole server's, so one unpinned routine, or a view over the wrong table, hands the tenant the server. A bootstrap superuser also owns every built-in routine.
- **On MySQL**, a routine, view or trigger runs with its definer's rights by default (`SQL SECURITY DEFINER`). A tenant on a registered server has its own account there from the start, and its migrations run as that account, so the definer is the tenant's account, not the admin account. The admin account is still the definer of anything made by hand or by a backup it loaded, which `tenants:db-users` makes the tenant's own and `tenants:doctor` lists (see [Who the definer is](/database/mysql#a-mysql-user-per-tenant)).

On MySQL an account counts as a superuser when it holds, globally, `SUPER`, `SYSTEM_USER`, `SET_ANY_DEFINER`, `SET_USER_ID` or `ALLOW_NONEXISTENT_DEFINER`, or a data privilege on `*.*` (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`, `EXECUTE`, `CREATE ROUTINE`, `ALTER ROUTINE`, `TRIGGER` or `FILE`): each lets what the admin account owns reach past the tenant databases. Privileges that reach the account only through a role aren't seen.

The account's rights can change after it's registered, so `tenants:doctor` and `tenants:server-check` look again, and warn, on every run. With the flag, registration warns too.

## Tenant accounts

**Every tenant on a registered server has its own account**, whatever `tenant_database_users` says for the default server:

- On PostgreSQL, a group role and two login roles, as for [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant).
- On MySQL, a user, as for [a MySQL user per tenant](/database/mysql#a-mysql-user-per-tenant).

The server's admin account creates them. Their credentials are stored in `tenant_database_users` with the server's name in the `server` column. A credential recorded for one server is never used on another.

PostgreSQL before 16, or an admin account without `CREATEROLE`, can't hold a role per tenant. `tenants:server-add` refuses such a server unless it's given `--insecure-shared-admin-account`. That flag names the risk: tenants there connect as the admin account, which can manage the server, so every tenant there could reach every other tenant's database there. `tenants:doctor` and `tenants:server-check` warn about such a server on every run.

The package's [text refusal of server-wide statements](/database/connections) runs on every connection to a registered server, whatever `sql_backstop` says.

Per-tenant locks stay in the central lock table, `tenant_database_user_locks`, whatever server the tenant is on.

## TLS

A server that isn't on loopback is reached with TLS, and its certificate and host name are verified: `sslmode=verify-full` on PostgreSQL, `ssl-mode=VERIFY_IDENTITY` on MySQL. This applies to the admin connection and to tenant connections alike, whatever the template's URL says.

Both are checked: the certificate must chain to a CA the connection trusts, and must name the host the server was registered with (`--host`, a name or an address). A certificate that's only encrypted, or that names another host, is refused. Which CAs are trusted depends on who connects:

- **The package's own connections** (requests, provisioning, the admin account, `tenants:doctor`) go through SQLx. SQLx trusts the CA file the template's URL names (`sslrootcert=` on PostgreSQL, `ssl-ca=` on MySQL) and the public CAs it bundles (Mozilla's list). It doesn't read the operating system's trust store.
- **`tenants:backup` and `tenants:restore`** run `pg_dump`, `pg_restore`, `mysqldump` and `mysql`, with the same mode and CA file, and trust only that file. Without one, the PostgreSQL tools read `~/.postgresql/root.crt`, and the MySQL tools refuse `VERIFY_IDENTITY`.

So for a server whose certificate a private CA signed, put the CA in the template's URL. One file serves every server registered from that template; it may hold several CAs. A server with a certificate from a public CA connects without one, but backups and restores need the CA file too. Either way, nothing falls back to an unverified connection: a connection that can't verify is refused.

`--insecure-plaintext` turns that off for one server. The name says what it does: passwords and tenant data cross the network in clear text. `tenants:doctor` and `tenants:server-check` warn about such a server off loopback on every run.

## Fingerprints

Each server has a fingerprint that the package records when the server is added: PostgreSQL's `system_identifier`, or MySQL's `@@server_uuid`. The fingerprint is checked:

- when the server's admin connection is set up in a process
- when a tenant connection on it is registered
- again after every [`readiness_revalidate_interval`](/reference/configuration)

A server whose fingerprint isn't accepted is refused with `ServerFingerprintMismatch`. So is a host name that now points at another server, which might hold a database with the same name.

**A server whose fingerprint is the central or template connection's is always refused**, under any name, by `tenants:server-add`, by `tenants:server-trust` and at every check. Otherwise a second name for the default server could reach the central database's server as a "tenant server".

A server may have several accepted fingerprints. `tenants:server-trust NAME` accepts the one the server reports now, beside those already accepted. Run it after a change you made on purpose:

- **MySQL failover.** A replica has its own `@@server_uuid`, so a failover changes the fingerprint. After promoting a replica you trust, run `tenants:server-trust`. Until you do, the server's tenants are refused.
- **PostgreSQL major upgrade.** The new version runs in a cluster that `initdb` made, whether you then use `pg_upgrade` or a dump and restore, and a new cluster has a new `system_identifier`. Run `tenants:server-trust` once the upgraded server is serving. Until you do, the server's tenants are refused.

## Moving a tenant between servers

Moving a tenant between servers isn't supported. A tenant whose `database_server` changes after it was provisioned is refused:

- by a connection this process registered on the old server
- by its stored account, recorded under the old server's name

Nothing is copied or dropped. Every command that drops or reads a tenant's database first reads the marker of the database under the tenant's name on the server the tenant names now, and refuses unless it carries the identity stored for the tenant: `Tenants::deprovision`, `tenants:drop-database`, `tenants:delete-due`, `tenants:restore`, `tenants:backup` and `tenants:usage`. A database of the same name on the other server, someone else's, is refused with `DatabaseNotOwned`, naming both identities, and nothing is dropped, cleared or read. This needs a finder that stores identities: for a tenant whose application doesn't track them, any database with a marker under its name is taken as its own.

To move a tenant, copy its database to the new server yourself while it's [down](/features/maintenance), deprovision it on the old one, and then provision it on the new one with that data. `tenants:doctor` lists a database on one server whose tenant names another.

## Backups

`tenants:backup` dumps a tenant on a registered server from that server, logging in as its admin account, with the TLS the server requires. `tenants:restore` restores it to that server the same way, then grants it to the tenant's own account there under the tenant's lock. See [Backing up and restoring tenants](/features/backups#tenants-on-a-registered-server).

## Pending databases

The [pending pool](/database/pending-databases) is on the default server only. `Tenants::provision_from_pending` provisions a tenant on a registered server as `Tenants::provision` does, and the report's `from_pool` is `false`.

## Commands

| Command | What it does |
|---|---|
| `tenants:server-add NAME --host=HOST --port=PORT --username=USER [--admin-database=DB] [--password-env=VAR] [--insecure-plaintext] [--insecure-shared-admin-account] [--insecure-superuser-admin-account]` | Connect as the admin account, check the server, and register it with its fingerprint. Refuses the central or template connection's server, a name already registered, a PostgreSQL server that can't hold a role per tenant without `--insecure-shared-admin-account`, and an admin account that is a superuser without `--insecure-superuser-admin-account` |
| `tenants:server-list` | List the registered servers: address, admin account, whether TLS is required, tenant accounts, and accepted fingerprints |
| `tenants:server-check [NAME]` | Reach each server as its admin account, and check its fingerprint. Exits with 1 if any is unreachable or reports a fingerprint that isn't accepted. Warns about an admin account that is a superuser, a shared admin account, and plain text off loopback |
| `tenants:server-trust NAME` | Accept the fingerprint the server reports now |
| `tenants:server-remove NAME` | Remove a server from the registry. Walks every tenant, and refuses while any names the server or any tenant account is recorded on it |

`tenants:list` shows each tenant's server and checks its database there, `tenants:usage` measures it there, and [scheduled deletion](/features/scheduled-deletion) deprovisions the tenant there, accounts included. `tenants:doctor` checks every registered server: the same checks as `tenants:server-check`, then orphans, credentials and leftover accounts on each server.
