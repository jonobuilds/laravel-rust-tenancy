# PostgreSQL

## Introduction

PostgreSQL is the default driver, and the one where the database server itself can keep tenants apart. Each tenant gets its own database on the same server as the template connection: `acme`'s is `tenant_acme`.

Turn on [a role per tenant](#a-postgresql-role-per-tenant) and each tenant's connections log in as a role that may connect to that tenant's database only. The server then refuses other tenants' databases and server-wide statements, however the SQL is written. This is the recommended setup, and it needs PostgreSQL 16 or later.

## Installing

The `postgres` feature is on by default, so the package's dependency line needs nothing extra:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.7.0-beta.3"
```

If you turn the package's default features off, add `features = ["postgres"]`.

## Tenant databases {#tenant-databases}

Each tenant's database is named `database_prefix` plus the tenant's key, on the template connection's server.

- **Names are at most 63 bytes**, PostgreSQL's limit for a name. The package checks the length before it builds any SQL.
- **The central connection's role needs `CREATEDB`**, to create and drop tenant databases.
- **The template is a `postgres://` URL or typed `PostgresOptions`.** A URL with a `dbname` parameter is refused: Laravel Rust applies it after the path, so every tenant would reach the template's database. Its `user` and `password` parameters are dropped from each tenant's URL, which carries the tenant's own credentials: Laravel Rust applies them after the URL's user, so a tenant would otherwise log in as the template's account.

## Connection poolers {#connection-poolers}

Laravel Rust 0.3 keeps named prepared statements per connection (`statement_cache_capacity`, 100 by default). A pooler in **transaction mode**, PgBouncer's `pool_mode = transaction` or Neon's `-pooler` host, may run each transaction on a different server session, where those statements don't exist. Turn the cache off on every URL that goes through one, the central connection's and the template's:

```dotenv
DATABASE_URL="postgres://app:secret@ep-example-123456-pooler.eu-west-2.aws.neon.tech/main?sslmode=verify-full&statement_cache_capacity=0"
```

Tenant connections take the template's URL, so they inherit it. The package's own sessions (role statements, locks, logins it checks) always run with the cache off.

Some of the package's work needs one server session from start to end, which a transaction-mode pooler doesn't give:

- **The migration lock without per-tenant roles** is a session-level advisory lock (`pg_advisory_lock`). Through a transaction-mode pooler it can be taken on one server session and checked on another, and `tenants:migrate` stops, saying the lock was lost. Run tenant migrations, and `migrate`, against the direct host (Neon's host without `-pooler`), or a pooler in session mode. With [per-tenant roles](#a-postgresql-role-per-tenant) the lock is a table locked in a transaction, which a transaction-mode pooler keeps on one session.
- **[The drop lock](/database/creating-and-removing-tenants#the-drop-lock)** belongs to a session on the admin connection's database. Through a transaction-mode pooler, making or removing a tenant, `tenants:migrate-fresh`, `tenants:restore` and claiming a pending database can stop, saying the lock was lost, with nothing dropped. Run them against the direct host too.
- **[Resource syncing](/features/resource-syncing#overlapping-calls)** holds a session-level advisory lock on the central database while it writes a copy.
- **[Schemas](/database/tenant-schemas) and [row-level security](/database/row-level-security)** set something when a session starts, which a transaction-mode pooler loses or hands to another client. Use a session-mode pooler or the direct host for both.
- **Plaintext role passwords** ([Laravel Cloud and Neon](#laravel-cloud-and-neon)) need the direct URL anyway.

Session-mode pooling needs none of this: each client connection keeps its server session, prepared statements included.

## Giving each tenant its own role {#a-postgresql-role-per-tenant}

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::{TenancyConfig, tenant_users};

let app = Application::configure()
    // The central table that holds each tenant's role and password, encrypted.
    .with_migrations(tenant_users::migrations())
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_database_users = true;
    })
    .create();
```

With `tenant_database_users` on, each tenant's connections log in as the tenant's own role, which owns nothing and may connect to its own database only. So **the server itself refuses server-wide statements**, such as dropping another tenant's database, however the SQL reaches it: from a `DO` block or a function too.

Without it, tenant connections share the template connection's role, and [server-wide statements have a limit](#what-a-tenant-connection-s-role-can-do).

The same switch gives each tenant [a MySQL user](/database/mysql#a-mysql-user-per-tenant) on MySQL.

### What it needs {#what-it-needs}

- **PostgreSQL 16 or later.** On an older server the application refuses to boot with the switch on (`PostgresTenantRoles`).
- **An admin account with `CREATEDB` and `CREATEROLE`, that isn't a superuser.** The admin account is the template connection's role, which creates tenant databases and roles and runs tenant migrations. Boot checks both privileges and warns about a superuser, as `tenants:doctor` does: see [Writing `SECURITY DEFINER` functions](#functions-that-run-as-the-admin-account) for why.
- **The `tenant_database_users` table**, from `tenant_users::migrations()`, and an `APP_KEY`: each tenant's password is stored encrypted with it.

### Turning it on {#setting-it-up}

1. As a superuser, give the admin account `CREATEROLE`. Here `app` is the role your connections log in as:

   ```sql
   ALTER ROLE app CREATEROLE;
   ```

2. Register `tenant_users::migrations()` and set `tenant_database_users = true`, as above. Deploy, and run `cargo run -- migrate`. It creates `tenant_database_users` and `tenant_database_user_locks`, which holds a [lock per tenant](#ending-a-tenant-s-sessions).

3. Give existing tenants their roles. Read the dry run first:

   ```bash
   cargo run -- tenants:db-users --dry-run
   ```

   ```bash
   cargo run -- tenants:db-users
   ```

   This creates each missing tenant's roles, grants them what the tenant's database holds, and [closes the central database](#databases-every-role-can-connect-to) to tenant roles.

4. Run `cargo run -- tenants:doctor`. It lists every database a tenant role can still connect to besides its own.

Until step 3 has run for a tenant, its requests are refused with `PostgresTenantRoles`: a tenant is never served as the admin account. New tenants get their roles when they're provisioned.

### What changes for your application {#what-changes-for-your-application}

::: warning Requests can't change the schema.
A tenant's role owns no table, so `CREATE TABLE`, `ALTER TABLE` and `DROP TABLE` from a request fail with "permission denied" or "must be owner". Move any schema change a request makes into a tenant migration.
:::

- **Tenant migrations run as the admin account**, on a connection of their own (`{connection}__admin`), and so do the provisioning marker and maintenance state. Tables a migration creates belong to the admin account and are granted to the tenant's role.
- **Tenant seeders run as the tenant's role**, as requests do.
- **A table another role owns can't be granted**, so a grant run fails on it, naming the fix: see [When a grant fails](#when-a-grant-fails).
- **Temporary tables are refused.** No tenant role is given `TEMPORARY`, and nothing in the package needs one. They're planned, with a per-tenant owner role: see the [roadmap](/project/roadmap).
- **Every tenant role can list every database's name**, and so every tenant's key. If a key is sensitive, such as a customer's name, use opaque keys. See [What every tenant role can see](#what-every-tenant-role-can-see).

## Rotating passwords {#rotating-passwords}

```bash
cargo run -- tenants:db-users --rotate
```

```bash
cargo run -- tenants:db-users --discard-old
```

Each tenant has two login roles. `--rotate` gives the idle one a new password and makes it the stored one, while the previous role keeps working. `--discard-old` then retires the previous role and ends its sessions.

::: warning A leaked password stays usable until `--discard-old`.
Processes that registered the tenant before the rotation keep logging in as the previous role, and sessions already open stay open. Run `--discard-old` to close a password that leaked; `--rotate` alone doesn't.
:::

A rotation that fails changes nothing: see [When rotation refuses](#when-rotation-refuses) and [How rotation works](#how-rotation-works).

### Repairing a password the tenant changed {#repairing-a-password}

```bash
cargo run -- tenants:db-users --rotate --repair --tenant=acme
```

PostgreSQL lets any role change its own password, so a tenant's SQL can. That stops the tenant's own new connections, and nothing else. `tenants:doctor` reports it, plain `--rotate` refuses and names `--repair`, and `--repair` moves the tenant to its other login role with a new password, ending the changed role's sessions. It refuses when the stored password still works, so it never discards a working one.

## Restoring missing roles {#missing-roles}

```bash
cargo run -- tenants:db-users --tenant=acme
```

`tenants:doctor` fails when a tenant's group or login role is missing (dropped by hand, say). `tenants:db-users` makes them again, with the stored password, and grants what the database holds. `--rotate` and `--discard-old` refuse until the roles are back.

## Closing other databases to tenant roles {#databases-every-role-can-connect-to}

```sql
REVOKE CONNECT ON DATABASE postgres, template1 FROM PUBLIC;
```

PostgreSQL lets every role connect to every new database, tenant roles included, and a tenant can set its own role's password. Tenant databases (and pending ones) are closed the moment they're made, with or without a role per tenant. With roles on, provisioning a tenant and `tenants:db-users` close the central one too, when the admin account owns it; otherwise `tenants:db-users` and `tenants:doctor` print the `REVOKE` for its owner. `postgres`, `template1` and any other database need a superuser to run the statement above: grant `CONNECT` first to the roles that need it, such as monitoring and backups.

This is recommended, not required: boot doesn't refuse without it, and some managed services don't allow it. See [Closing databases](#closing-databases).

## Laravel Cloud and Neon {#laravel-cloud-and-neon}

Laravel Cloud's Serverless Postgres runs on Neon, whose control plane refuses a role password given as a SCRAM-SHA-256 verifier ("Neon only supports being given plaintext passwords"). Have the package send the password itself:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::{TenancyConfig, TenantUserPasswords, tenant_users};

let app = Application::configure()
    .with_migrations(tenant_users::migrations())
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_database_users = true;
        tenancy.tenant_user_passwords = TenantUserPasswords::Plaintext;
    })
    .create();
```

A password sent as written must reach only the server, so **the template connection must verify the server's certificate and host name**. Use the direct (not pooled) URL, with `sslmode=verify-full`:

```dotenv
DATABASE_URL="postgres://app:secret@ep-example-123456.eu-west-2.aws.neon.tech/main?sslmode=verify-full"
```

Neon's certificates are signed by a public CA, so `verify-full` alone works: without `sslrootcert`, Laravel Rust 0.3 trusts the public CAs it bundles (Mozilla's list) and the operating system's store. To trust **only** the system's CA bundle, name it: `sslrootcert` makes the connection trust that file and nothing else, the bundled list included.

```dotenv
# Debian and Ubuntu (Laravel Cloud and most containers); on macOS, /etc/ssl/cert.pem
DATABASE_URL="postgres://app:secret@ep-example-123456.eu-west-2.aws.neon.tech/main?sslmode=verify-full&sslrootcert=/etc/ssl/certs/ca-certificates.crt"
```

No Cargo feature or environment variable is involved. (Under `laravel-rust` 0.2, `sslrootcert` added to the bundled list instead of replacing it; see [UPGRADE.md](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPGRADE.md#upgrading-to-030-beta1).) For a server signed by your own CA, name its file instead.

With `TenantUserPasswords::Plaintext` the application refuses to boot unless the template connection uses `verify-full` or reaches a server on loopback or a Unix socket, and every statement that sets a password checks its own connection the same way, so a [registered server](/database/database-servers) reached with `--insecure-plaintext` is refused too. There is no override. Loopback is trusted as it is: if a local proxy (PgBouncer, an SSH tunnel) forwards it elsewhere, make sure that hop is encrypted.

What else to know:

- **The server may log the statement.** The package never logs a password, in either mode: its role statements run on a session no query listener sees, Laravel Rust's trace spans replace their literals with `?`, the server's messages are redacted before they reach an error, and each statement that sets a password is sent on its own, so a failing grant doesn't make the server log it. But a `CREATE ROLE … PASSWORD '…'` the server receives can appear in the server's own logs if it logs statements (or if that statement itself fails), and Neon controls its logs. Rotate (`tenants:db-users --rotate`, then `--discard-old`) if you have reason to think they leaked.
- **The `postgres` database stays reachable by every role.** On Neon it's owned by `cloud_admin`, so nobody you control can revoke `PUBLIC`'s `CONNECT` on it, and `tenants:doctor` keeps listing it. It holds no tenant data. Tenant databases and the central database are closed as everywhere else.
- **Without the setting, nothing is left behind.** Provisioning fails at the first role, the error names `tenant_user_passwords`, and the database the run created is dropped. The package doesn't retry in plaintext by itself.

## Login names with a suffix {#login-suffix}

Some hosts route a connection by the end of its user name: PlanetScale adds `.` and the branch ID, and Supabase's pooler adds `.` and the project reference. The role on the server doesn't have that ending. Give it in `postgres_login_suffix`, so tenants' roles are routed too:

```rust
use laravel::Application;
use laravel_rust_tenancy::TenancyConfig;

let app = Application::configure().with_config(|config, _env| {
    let tenancy = config.section_mut::<TenancyConfig>();
    tenancy.tenant_database_users = true;
    tenancy.postgres_login_suffix = ".abcd1234".into();
});
```

Each tenant's role keeps its own name on the server, and its connections log in as that name with the suffix. The template connection's user name must end with the suffix, or the application refuses to boot. [Registered servers](/database/database-servers) don't use it.

## Running tenant migrations {#migrations}

```bash
cargo run -- tenants:migrate
```

Each tenant migration runs in a transaction, with its row in `tenant_migrations`, so a migration that fails leaves nothing behind and the next run tries it again.

Two runs against one tenant take turns. A run waits at most [`migration_lock_timeout`](/reference/configuration) (30 seconds by default), then fails with `MigrationLockTimeout`, having migrated nothing, and names the session holding the lock. Run it again. See [The migration lock](#the-migration-lock).

## Writing `SECURITY DEFINER` functions {#functions-that-run-as-the-admin-account}

```sql
ALTER FUNCTION add_note(text) SET search_path = public, pg_temp;
```

With a role per tenant, a `SECURITY DEFINER` function a tenant migration creates runs as the admin account, whoever calls it. **If its `search_path` isn't pinned, a tenant can make it run SQL of the tenant's choosing with the admin account's rights.** Pin it, with `pg_temp` last, in a later tenant migration as above, or when you create the function:

```sql
CREATE FUNCTION add_note(body text) RETURNS void
    LANGUAGE sql SECURITY DEFINER
    SET search_path = public, pg_temp
    AS $$ INSERT INTO public.notes (body) VALUES (body) $$;
```

- **Write the list unquoted**, or quote each schema on its own. `'public, pg_temp'`, one quoted string, names a single schema and fails the check.
- **Qualify what the function uses**: `public.notes`, `pg_catalog.text`.
- **Better still, avoid `SECURITY DEFINER` in a tenant database.** Its tables are already the tenant's.

Every tenant migration run, `tenants:db-users` and `tenants:doctor` take `EXECUTE` away from an unpinned function and fail, naming it and this fix. See [How unpinned functions are caught](#how-unpinned-functions-are-caught).

## Running without a role per tenant {#what-a-tenant-connection-s-role-can-do}

If your application logs a warning at boot that points here, this section is for you.

::: danger Without a role per tenant, a tenant's SQL can alter other tenants' databases.
Tenant connections then log in as the template connection's role, which owns every tenant database it created, so one SQL injection in a tenant's request can rename another tenant's database or change its settings, past the package's text refusal. Turn on [a role per tenant](#a-postgresql-role-per-tenant) on PostgreSQL 16 or later; until then, [protect the central database](#without-a-role-per-tenant).
:::

Each tenant's reads and writes still stay in its own database; [Known limits](/project/known-limits#postgresql-without-a-role-per-tenant) lists what the shared role can do beyond them. The boot warning, which `tenants:doctor` repeats, appears while that role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database.

### Protecting the central database {#without-a-role-per-tenant}

Have the central database owned by a role other than the one tenant connections use. As a superuser, where `app` is the role your connections log in as and `app_central` is the central database:

```sql
CREATE ROLE app_central_owner NOLOGIN;
ALTER DATABASE app_central OWNER TO app_central_owner;
-- Connected to app_central. Since PostgreSQL 15 the public schema belongs to the
-- database's owner, so give the application back what it had through ownership.
GRANT USAGE, CREATE ON SCHEMA public TO app;
```

No tenant connection can then alter, rename or drop the central database, however the SQL is written. Try it on a copy first. Other tenants' databases are still exposed, so also:

- **Don't give the shared role `CREATEROLE` or superuser.** It needs only `CREATEDB`.
- **Store each tenant's [database identity](/database/database-identity)**, as the built-in tenant model does. A renamed or swapped database is then refused, never served to the wrong tenant.

### What the package refuses {#what-the-package-refuses}

The package reads every statement on a PostgreSQL tenant connection and refuses server-wide ones, such as `ALTER DATABASE`, with `OutsideTenantDatabase`. It's a text filter, a backstop rather than a boundary: SQL built inside a `DO` block or a function gets past it. [How isolation works](/guide/how-isolation-works#server-wide-statements-on-postgresql) lists what it refuses and what it can't see.

## Single-database mode {#single-database-mode}

Single-database mode is supported with [row-level security](/database/row-level-security), where the server adds the tenant to every query. Without it the mode is experimental: the package scopes at the application level only. See [Single-database mode](/single-database).

## Under the hood

### Creating and dropping databases {#creating-and-dropping-databases}

`PostgresDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE … WITH (FORCE)` on the central connection. Straight after `CREATE DATABASE` it revokes `CONNECT` and `TEMPORARY` from `PUBLIC` and grants them back to the template connection's role (when a role of that name exists: a pooler such as Supavisor maps its user names to roles), so a new database is never open to other roles, even for a moment; if that fails, it drops the database again, and if that fails too, the error says so and gives the statement. A `PostgresDatabaseManager::new` you build yourself grants nothing back: tenant connections that log in as another role than the admin account need `CONNECT` granted. `WITH (FORCE)` ends other sessions on the database being dropped, but only those the central role may signal. Another role's session, such as an autovacuum worker or a monitoring tool, fails the drop with "permission denied to terminate process". The manager then tries again, five times over about 1.5 seconds, and returns the error if the session is still there. MySQL waits for other sessions instead, and SQLite removes the file regardless, so they don't need this.

Each drop holds [the drop lock](/database/creating-and-removing-tenants#the-drop-lock): an advisory lock on the session that sends it. With a role per tenant it's a row of the central `tenant_database_user_locks` table instead, and the session is marked by its `application_name` (`tenancy_drop:` and a digest). PostgreSQL shows every role the advisory locks others hold, so a tenant's role could take the same one and hold up another tenant's drop. A mark counts only on the admin account's own sessions.

A new tenant connection is checked once, with `SELECT current_database()`. Then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

### The roles {#the-roles}

The admin account creates and drops tenant databases and roles, and owns every tenant database, table and marker. Grants run after every tenant migration run that succeeds, and by `tenants:db-users`; when an object belongs to another role, the admin account can't grant on it, and the tenant's roles would silently lack it, so the grant fails instead ([below](#when-a-grant-fails)).

Each tenant gets three roles, named `tenant_user_prefix` (1 to 18 characters here) plus 12 random letters and digits:

| Role | Attributes | What it holds |
|---|---|---|
| The group role, `tnt_x` | `NOLOGIN`, no other attributes | `CONNECT` on its own database. In it: `USAGE` on its schemas; `SELECT`, `INSERT`, `UPDATE` and `DELETE` on tables; `USAGE` and `SELECT` on sequences; `EXECUTE` on each routine that isn't `SECURITY DEFINER` or [pins `pg_temp` last](#functions-that-run-as-the-admin-account); `SELECT` only on the provisioning marker; nothing on `tenant_migrations`, its sequence or the migration lock table. Never `TEMPORARY`. It owns its [large objects](#large-objects) |
| Two login roles, `tnt_x_1` and `tnt_x_2` | `LOGIN INHERIT`, no other attributes | Membership in the group. Tenant connections log in as the stored one; the other has a random password nothing stores. Rotation alternates between them |

`CONNECT` and `TEMPORARY` on each tenant database are revoked from `PUBLIC`, and `CREATE` on its `public` schema. Default privileges are set, so tables, sequences and schemas a later migration creates are granted the same way.

**Routines are default-deny.** `EXECUTE` on the admin account's routines is revoked from `PUBLIC`, now and by default, and nothing grants it to the tenant by default, so a routine a migration creates is the tenant's only once the next grant run has checked it. A migration run that fails part-way also takes `EXECUTE` away from any unpinned `SECURITY DEFINER` routine before it reports the failure.

Every run, whether it succeeds, fails or refuses the tenant, first revokes `TEMPORARY` from the tenant's group and login roles, and `EXECUTE` from `PUBLIC` on every routine the admin account owns whose access list is unset or grants `PUBLIC`, in any schema. A routine a superuser made elsewhere and handed to the admin account (`ALTER FUNCTION … OWNER TO`) keeps PostgreSQL's implicit grant to `PUBLIC` until then. Extensions' routines are left alone, and so are PostgreSQL's own (those `initdb` made, and any in `pg_catalog`, another `pg_` schema or `information_schema`), which an admin account that is the server's bootstrap superuser owns. The package's own tables are excluded each time: `PUBLIC` and the tenant's roles hold nothing on them but `SELECT` on the marker.

`tenants:doctor` reports a tenant role that holds `TEMPORARY` (granted by hand, say), and `tenants:db-users` revokes it. The marker is read schema-qualified (`public.tenant_provisioning`) everywhere, so a temporary table of that name can't stand in for it.

### When a grant fails on another role's object {#when-a-grant-fails}

Grants fail when a table, sequence or routine in the tenant's database belongs to a role other than the admin account (an extension's objects aside), because the admin account can't grant on it. The error names the object, its owner and the fix. As that owner or a superuser, hand the object over, then grant again:

```sql
ALTER TABLE projects OWNER TO app;
```

```bash
cargo run -- tenants:db-users --tenant=acme
```

### Passwords {#passwords}

Passwords are 40 random letters and digits (`laravel::str::random`, the operating system's secure generator). By default (`TenantUserPasswords::Scram`) the server is sent a SCRAM-SHA-256 verifier computed by the package, never the password, so no statement, query listener or server log holds it. With [`TenantUserPasswords::Plaintext`](#laravel-cloud-and-neon) the server is sent the password itself, over a connection that verifies the server. In both modes the role statements run on a session of the package's own, from a database manager the application never sees: no query listener or hook is given them, each is sent alone as an unnamed statement (never as text, which the PostgreSQL driver logs at `DEBUG` and Laravel Rust forwards to `tracing`, and never cached or retried), and Laravel Rust's `db_query` trace span records them with every literal replaced by `?`. A failed statement's error, `COMMIT` included, is rebuilt from the server's message with every password and verifier replaced by `[redacted]`; Laravel's own error, which quotes the statement, is dropped. A new password is logged in with before it's stored. They're kept in the central `tenant_database_users` table, encrypted with the application key, as [MySQL's](/database/mysql#where-the-credentials-are-kept) are.

### Large objects {#large-objects}

Large objects (`lo_create`, `lo_from_bytea`) belong to the login role whose session made them. `--rotate`, `--repair` and `--discard-old` give the previous login role's large objects to the group, so the next login role reads and removes them. They're moved before anything else changes, 1,000 to a transaction, so any number fits the server's lock table. If they can't all be moved, the command stops with the tenant still on its current role.

A large object the previous role's sessions make after a rotation is unreadable to the new role until `--discard-old`, which ends those sessions and moves it. Large objects the admin account owns, such as ones requests made before the switch to a role per tenant, aren't moved: see [Known limits](/project/known-limits). A login role can make nothing else that outlives its session, and no temporary objects at all.

### Rotating passwords, step by step {#how-rotation-works}

`tenants:db-users --rotate` first logs in with the stored password. When it works, the idle login role gets a new password and becomes the stored one; the previous role keeps working, with its sessions, so connections other processes open meanwhile still log in.

- A process moves to the stored role when its registration is replaced (a restart, an idle eviction), or when `--discard-old` ends the sessions it holds. Its next connections then log in with what's stored.
- Waiting for `readiness_revalidate_interval` before `--discard-old` changes nothing: a revalidated registration keeps its credential.
- A tenant can also change its own login role's settings (`ALTER ROLE CURRENT_USER SET default_transaction_read_only = on`, say), which affects only that role. Each rotation resets both login roles' own settings (`ALTER ROLE … RESET ALL`), and finishes by logging in with what's stored. `tenants:doctor` lists every setting on a tenant's login roles.
- `--repair` is needed only when the server rejects the stored password: the tenant changed it, or an administrator let it expire, which the server reports the same way on purpose (see [Known limits](/project/known-limits)).

### When rotation refuses {#when-rotation-refuses}

Any failure other than a rejected password changes nothing, with or without `--repair`:

- a connection limit, a timeout, or the server out of reach;
- a login role or the group missing: see [Restoring missing roles](#missing-roles);
- a stored password the application key can't decrypt. Put the key that encrypted it back in `APP_KEY` or `APP_PREVIOUS_KEYS`.

### Making missing roles again {#making-missing-roles-again}

`tenants:db-users --tenant=KEY` makes the stored login role with its stored password, the other with a random password nothing stores, and the group with its database grants and both memberships. It then grants what the database holds, and logs in with what's stored. `--dry-run` names the roles it would make.

### Closing databases {#closing-databases}

PostgreSQL grants `CONNECT` on every new database to `PUBLIC`, which includes every tenant role. A tenant role can't use it from SQL: a session can't switch databases, and `dblink` needs a superuser to install. But whoever holds its password could connect there directly, if they can reach the server.

- Provisioning a tenant revokes `PUBLIC`'s `CONNECT` on the central database before it makes the tenant's roles, when the admin account owns it, and grants `CONNECT` back to the admin account and the central connection's role: `REVOKE CONNECT ON DATABASE "app_central" FROM PUBLIC; GRANT CONNECT ON DATABASE "app_central" TO CURRENT_USER, "app"`. It logs a warning when it does, naming the statement. When another role owns it, provisioning logs a warning and goes on. Roles that reached the central database only through `PUBLIC` (a reporting user, a read replica's user) need `CONNECT` granted. Tenants on a [registered server](/database/database-servers) don't touch it, since their roles live on another server.
- `tenants:db-users` does the same once, and `--dry-run` shows it. When another role owns it, `tenants:db-users` and `tenants:doctor` print the statement for that owner, or a superuser, to run: `REVOKE CONNECT ON DATABASE "app_central" FROM PUBLIC;`. Then grant `CONNECT` back to any role that needs it.
- `postgres` and `template1` usually belong to the bootstrap superuser, so only a superuser can revoke it. Revoking it stops every role that has `CONNECT` only through `PUBLIC` connecting to them.
- `tenants:doctor` lists every database a tenant role can connect to besides its own, as a warning, without failing.

### Ending a tenant's sessions {#ending-a-tenant-s-sessions}

The admin account holds no standing privileges of a tenant's roles. Having created them, it holds the `ADMIN`-only membership PostgreSQL 16 and later give a role's creator, which lets it change their passwords and drop them, and nothing else. To end a login role's sessions (`--discard-old`, the `--repair` rotation, dropping a tenant's database, undoing a half-made tenant), it grants itself membership in that role (`INHERIT TRUE, SET FALSE`), ends them, and revokes it.

- **A per-tenant lock** surrounds each of these, and creating, rotating, repairing, making missing roles again and dropping its roles. It's a row in the central `tenant_database_user_locks` table, locked with `SELECT … FOR UPDATE` in a transaction on a connection of its own. Tenant roles can't reach it: they can't connect to the central database once it's [closed](#databases-every-role-can-connect-to), and hold no privilege on the table.
- Two processes acting on one tenant wait for each other, at most `migration_lock_timeout` (30 seconds by default), then fail with `PostgresTenantRoles`, naming the session that holds the lock, and change nothing. Each reads the tenant's stored role inside the lock, and finishes by logging in with what's stored. Deprovisioning retires the tenant's row before it drops the roles, so a tenant made again under the key always gets new role names, and a `DROP ROLE` that reaches the server late can't take its roles. If they can't be dropped, `tenants:doctor` lists them until the tenant is deprovisioned again, or until `tenants:db-users --tenant=KEY` if it has been made again.
- The lock's session exempts itself from `idle_in_transaction_session_timeout`. Its connection is taken out of the central pool, which opens another in its place, so **lock connections aren't bounded by the central pool's size**: see [Known limits](/project/known-limits).
- **A membership a crash leaves behind**, between the grant and the revoke, is cleared by the next of these on that tenant. `tenants:doctor` lists every one and fails; `tenants:doctor --revoke-admin-memberships` revokes them.

### What the server refuses {#what-the-server-refuses}

Checked on PostgreSQL 18.6 with the package's refusal switched off, sending each statement raw on a tenant connection with a role per tenant (`part_1_statements_are_refused_by_the_server` in `tests/postgres_runtime_roles.rs`). The server refused all of these:

- `CREATE DATABASE`; `ALTER DATABASE … SET`, `RENAME` and `OWNER`, on another tenant's database, the central one and the tenant's own; `DROP DATABASE` on another tenant's and the central one; the same `ALTER`, `RENAME` and a `GRANT CONNECT` from a `DO` block;
- `CREATE ROLE`; `ALTER ROLE` on another tenant's login role and on the tenant's own group; granting its own group to another tenant's role;
- `ALTER SYSTEM`, `CREATE TABLESPACE`, `REASSIGN OWNED`, `CREATE EXTENSION dblink`;
- `pg_terminate_backend` on another tenant's and the central database's sessions ("permission denied to terminate process");
- `UPDATE` and `DELETE` on the marker, `DELETE FROM tenant_migrations`;
- `CREATE TEMPORARY TABLE`, `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, `TRUNCATE`.

What the server allowed: `ALTER ROLE CURRENT_USER SET …` and `… IN DATABASE … SET …`, `DROP OWNED BY CURRENT_USER` (it owns nothing, so it does nothing), and `ALTER ROLE CURRENT_USER PASSWORD …`. These affect only that login role, and fail closed: see [Repairing a password the tenant changed](#repairing-a-password).

### What every tenant role can see {#what-every-tenant-role-can-see}

PostgreSQL lets every role read the system catalogs and statistics views, for every database on the server, and the package doesn't change that: revoking them from `PUBLIC` breaks clients, drivers and tools. From any tenant connection, SQL can list:

- **every database's name** (`pg_database`). Tenant databases are named `database_prefix` plus the tenant's key, so **this lists every tenant's key**;
- **every role's name and attributes** (`pg_roles`), not passwords;
- **every session on the server** (`pg_stat_activity`): its process ID, database, role and application name. Its client address, start time, state and query text only for the role's own sessions (checked on PostgreSQL 18.6);
- **each database's counters** (`pg_stat_database`): transactions, rows read and written, blocks read, deadlocks, temporary files.

It can't read another database's rows, tables or schema, or the central database's. A server, or a cluster, per application keeps other applications out of these lists; nothing on one server hides tenants from each other here.

### How unpinned functions are caught {#how-unpinned-functions-are-caught}

A `SECURITY DEFINER` routine looks names up (tables, functions, and types too) through the caller's `search_path`. The admin account it runs as has `CREATEDB` and `CREATEROLE`. A session's temporary schema is searched first unless `search_path` names `pg_temp`, so a tenant with `TEMPORARY` could put a table, function or type of the same name there for an unpinned function to find. Three things stand in the way, each enough on its own for the attacks the [security reviews](/project/security-reviews) found:

1. **No tenant role is given `TEMPORARY`**, and no tenant role can create in a schema the admin account's routines search.
2. **The package checks every routine.** After every tenant migration run, and in `tenants:db-users` and `tenants:doctor`, it lists the `SECURITY DEFINER` routines the admin account owns in the tenant's database whose `search_path` doesn't end with `pg_temp` as a schema of its own, reading the setting as the server does. `SET search_path = 'public, pg_temp'` (one quoted string) names a single schema called `public, pg_temp`, so it fails; `SET search_path = public, pg_temp` and `SET search_path = "public", "pg_temp"` pass. An element starting `pg_temp` anywhere but last fails too. It revokes `EXECUTE` on each from `PUBLIC` and the tenant's roles, and fails with an error naming each one and the fix.
3. **`EXECUTE` is default-deny** ([above](#the-roles)): a routine is executable by the tenant only after a grant run that checked it, so a migration run that fails before the check leaves nothing new callable.

The check runs on every `tenants:migrate`, with nothing pending too: a routine whose pin is removed later (by hand, say) loses the tenant's `EXECUTE` at the next run, which fails naming it, as `tenants:db-users` does.

### The migration lock {#the-migration-lock}

Runs against one tenant take turns through a lock held on a connection taken out of the pool.

- **Without a role per tenant**, the lock is a session-level advisory lock (`pg_advisory_lock`). Advisory locks belong to a database, so each tenant has its own. Any session on the tenant's database can take it, the tenant's own connections included, which is why the wait is bounded.
- **With a role per tenant**, the lock is the table `public.tenant_migration_lock` in the tenant's database, locked `IN EXCLUSIVE MODE` in a transaction. The admin account creates it and grants it to no one: its privileges are revoked from `PUBLIC` and every other role in the transaction that creates it, and again by every grant run. So a tenant's roles can't lock it in any mode, `ACCESS SHARE` included, and can't hold the tenant's migrations back.

The lock's session sits idle while the migrations run on another connection, so it exempts itself from the server's idle timeouts: `idle_in_transaction_session_timeout` for the table lock, `idle_session_timeout` for the advisory one. A run checks it still holds the lock before each migration and after the last. If the lock's session has ended (an administrator ended it, say), the run stops and says so, naming the migration it didn't run, since another run may be migrating the tenant too.

`MigrationLockTimeout` names the session holding the lock by its process ID, role, database and application name. PostgreSQL rolls schema changes back with the transaction, which is why a failed tenant migration leaves nothing behind.

### The query guards {#the-query-guards}

The guards read statements as PostgreSQL does: nested `/* */` comments, `"…"` identifiers, and dollar-quoted (`$$ … $$`) and escape (`E'…'`) strings. A dollar-quoted body is never read, so a `DO` block's or a function's SQL isn't seen. In single-database mode, a write to a tenant table that holds a dollar-quoted or escape string is refused, because the guard can't read past it reliably.

The tests `known_limit_a_do_block_runs_server_statements_unseen` and `known_limit_functions_act_on_the_server_unseen` in `tests/postgres_server_statements.rs` record what the [text refusal](#what-the-package-refuses) doesn't see. They're ignored by design, and pass when run.

### What it costs {#what-it-costs}

Measured on PostgreSQL 18.6, on one local server, with the admin account an ordinary role with `CREATEDB` and `CREATEROLE` (`admin_membership_scales_to_2000_tenants` in `tests/postgres_runtime_roles.rs`, ignored by default; run it with `--ignored --nocapture`). The 2,000-tenant column has 1,990 more tenants' roles, made as provisioning makes them, without databases. Medians, from two runs:

| | 10 tenants | 2,000 tenants |
|---|---|---|
| Provisioning a tenant: database, roles, one migration, grants | 107 ms, 108 ms | 151 ms, 161 ms |
| A new admin connection, then `SELECT 1` | 1.36 ms, 1.36 ms | 1.39 ms, 1.57 ms |

**Role statements slow as the tenant count grows**, because of the `ADMIN` memberships PostgreSQL 16 and later give a role's creator: the admin account holds one in every tenant role, 6,000 at 2,000 tenants. Timed one at a time with `psql` on the same server, a role statement took about 0.1 ms with no other tenants. At 2,000 tenants, `CREATE ROLE` took 0.4 to 0.9 ms, `GRANT` 7 to 14 ms, and ending a login role's sessions (grant, terminate, revoke) about 18 ms. Nothing was measured beyond 2,000 tenants, or on other hardware.

That's why the admin account is granted membership only around ending sessions. A build that kept it a standing `INHERIT` member of every login role took 208 ms to provision a tenant at 2,000 tenants, and 51 seconds to make the 1,990 tenants' roles, against 6.6 seconds now.

### Protecting the central database, checked {#protecting-the-central-database-checked}

[Handing the central database to another owner](#without-a-role-per-tenant) leaves tables `app` already created its own. Checked on PostgreSQL 18, with `app` an ordinary role with `CREATEDB`: afterwards `app` still creates tables in the central database, writes to the ones it had, and creates tenant databases, and the server refuses to alter, rename or drop the central database, from a `DO` block too. With a role per tenant the admin account needs `CREATEROLE`, and tenant connections don't use it.
