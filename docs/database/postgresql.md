# PostgreSQL

PostgreSQL is the default driver: the `postgres` feature is on unless you turn default features off.

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.2.0-beta.2"
```

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key: `tenant_acme`. Names are at most **63 bytes**, PostgreSQL's identifier limit, checked before any SQL is built.
- `PostgresDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE … WITH (FORCE)` on the central connection, so its role needs `CREATEDB`. `WITH (FORCE)` ends other sessions on the database being dropped, but only those the central role may signal: another role's session (an autovacuum worker, a monitoring tool) fails the drop with "permission denied to terminate process". The manager then tries again, five times over about 1.5 seconds, and returns the error if the session is still there. MySQL waits for other sessions instead, and SQLite removes the file regardless, so they don't need this.
- The template is a `postgres://` URL or typed `PgConnectOptions`. A URL with a `dbname` parameter is refused: `SQLx` applies it after the path, so every tenant would reach the template's database.
- A new tenant connection is checked once, with `SELECT current_database()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. PostgreSQL rolls schema changes back with the transaction, so a migration that fails leaves nothing behind, and the next run retries it.

Runs against one tenant take turns through a lock held on a connection taken out of the pool. A run waits for it at most [`migration_lock_timeout`](/reference/configuration) (30 seconds by default), then fails with `MigrationLockTimeout`, having migrated nothing; the error names the session holding the lock (its process ID, role, database and application name). Run it again.

- **Without [a role per tenant](#a-postgresql-role-per-tenant)**, the lock is a session-level **advisory lock** (`pg_advisory_lock`). Advisory locks belong to a database, so each tenant has its own. Any session on the tenant's database can take it, the tenant's own connections included, which is why the wait is bounded.
- **With a role per tenant**, the lock is the table `public.tenant_migration_lock` in the tenant's database, locked `IN EXCLUSIVE MODE` in a transaction. The admin account creates it and grants it to no one: its privileges are revoked from `PUBLIC` and every other role in the transaction that creates it, and again by every grant run, so a tenant's roles can't lock it in any mode, `ACCESS SHARE` included, and can't hold the tenant's migrations back.

The lock's session sits idle while the migrations run on another connection, so it exempts itself from the server's idle timeouts: `idle_in_transaction_session_timeout` for the table lock, `idle_session_timeout` for the advisory one. **A run checks it still holds the lock before each migration and after the last**; if the lock's session has ended (an administrator ended it, say), the run stops and says so, naming the migration it didn't run, since another run may be migrating the tenant too.

## A PostgreSQL role per tenant

Turn on `tenant_database_users` (0.1.0-beta.7 and later), and each tenant gets its own roles. Tenant connections log in as the tenant's role, which owns nothing and holds `CONNECT` on its own database only, so **the server itself refuses server-wide statements**, however the SQL reaches it: from a `DO` block or a function too. With it on, PostgreSQL database-per-tenant mode is supported without the [limit below](#what-a-tenant-connection-s-role-can-do); with it off, nothing changes from 0.1.0-beta.6.

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::{TenancyConfig, mysql_users};

let app = Application::configure()
    // The central table that holds each tenant's role and password, encrypted. The module is
    // named for MySQL, where it started; PostgreSQL uses the same table.
    .with_migrations(mysql_users::migrations())
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_database_users = true;
    })
    .create();
```

`tenant_database_users` is the switch for both drivers. `mysql_tenant_users`, the 0.1.0-beta.4 name, still turns it on, on MySQL only.

### What it needs

- **PostgreSQL 16 or later.** On an older server the application refuses to boot with the switch on (`PostgresTenantRoles`), and the [limit below](#what-a-tenant-connection-s-role-can-do) applies, with 0.1.0-beta.6's refusal.
- **The template connection's role (the admin account) needs `CREATEDB` and `CREATEROLE`**, and should not be a superuser. Boot checks both, and warns when it's a superuser, as `tenants:doctor` does: the admin account owns what tenant migrations create, so a `SECURITY DEFINER` routine or a view a migration makes runs with its rights, which for a superuser are the whole server's. The admin account creates and drops tenant databases and roles, owns every tenant database, table and marker, and runs tenant migrations.
- **The `tenant_database_users` table** in the central database (`mysql_users::migrations()`), and an `APP_KEY`: passwords are stored encrypted with it.

### Setting it up

1. Give the template connection's role `CREATEROLE`, as a superuser: `ALTER ROLE app CREATEROLE;`, where `app` is the role your connections log in as. It already has `CREATEDB`.
2. Register `mysql_users::migrations()`, set `tenant_database_users = true`, deploy, and run `migrate`. It creates `tenant_database_users`, which holds each tenant's role and password, and `tenant_database_user_locks`, which holds the [per-tenant locks](#ending-a-tenant-s-sessions).
3. Run `tenants:db-users --dry-run`, read it, then `tenants:db-users`. For each tenant without roles it creates them and grants them what the tenant's database holds. **It also closes the central database** (below). `--dry-run` prints, for each tenant, what it would grant and revoke, the roles it would make again, and what would fail (an [unpinned function](#functions-that-run-as-the-admin-account), an object another role owns), and the statement it would run on the central database.
4. Run `tenants:doctor`. It lists every database a tenant role can still connect to besides its own; see [Databases every role can connect to](#databases-every-role-can-connect-to).

Until step 3 has run for a tenant, its requests are refused with `PostgresTenantRoles`: a tenant with no role is never served as the admin account. Provisioning makes new tenants' roles itself.

### The roles

Each tenant gets three roles, named `mysql_tenant_user_prefix` (1 to 18 characters here) plus 12 random letters and digits:

| Role | Attributes | What it holds |
|---|---|---|
| The group role, `tnt_x` | `NOLOGIN`, no other attributes | `CONNECT` on its own database. In it: `USAGE` on its schemas; `SELECT`, `INSERT`, `UPDATE` and `DELETE` on tables; `USAGE` and `SELECT` on sequences; `EXECUTE` on each routine that isn't `SECURITY DEFINER` or [pins `pg_temp` last](#functions-that-run-as-the-admin-account); `SELECT` only on the provisioning marker; nothing on `tenant_migrations`, its sequence or the migration lock table. Never `TEMPORARY`. It owns its large objects (below) |
| Two login roles, `tnt_x_1` and `tnt_x_2` | `LOGIN INHERIT`, no other attributes | Membership in the group. Tenant connections log in as the stored one; the other has a random password nothing stores. Rotation alternates between them |

`CONNECT` and `TEMPORARY` on each tenant database are revoked from `PUBLIC`, and `CREATE` on its `public` schema. Default privileges are set, so tables, sequences and schemas a later migration creates are granted the same way. **Routines are default-deny**: `EXECUTE` on the admin account's routines is revoked from `PUBLIC`, now and by default, and nothing grants it to the tenant by default, so a routine a migration creates is the tenant's only once the next grant run has checked it. A migration run that fails part-way also takes `EXECUTE` away from any unpinned `SECURITY DEFINER` routine before it reports the failure. Every run, whether it succeeds, fails or refuses the tenant, first revokes `TEMPORARY` from the tenant's group and login roles and `EXECUTE` from `PUBLIC` on every routine the admin account owns whose access list is unset or grants `PUBLIC`, in any schema: a routine a superuser made elsewhere and handed to the admin account (`ALTER FUNCTION … OWNER TO`) keeps PostgreSQL's implicit grant to `PUBLIC` until then. Extensions' routines are left alone, and so are PostgreSQL's own (those `initdb` made, and any in `pg_catalog`, another `pg_` schema or `information_schema`), which an admin account that is the server's bootstrap superuser owns. The package's own tables are excluded each time: `PUBLIC` and the tenant's roles hold nothing on them but `SELECT` on the marker.

Grants run after every tenant migration run that succeeds, and by `tenants:db-users`. They fail, naming the object, its owner and the fix, when a table, sequence or routine in the tenant's database belongs to a role other than the admin account (an extension's objects excepted): the admin account can't grant on it, and the tenant's roles would silently lack it. Run `ALTER TABLE … OWNER TO` the admin account, as that owner or a superuser, then `tenants:db-users --tenant=KEY`.

**Passwords** are 40 random letters and digits (`laravel::str::random`, the operating system's secure generator). The server is sent a SCRAM-SHA-256 verifier computed by the package, never the password, so no statement, query listener or server log holds it. A new password is logged in with before it's stored. They're kept in the central `tenant_database_users` table, encrypted with the application key, as [MySQL's](/database/mysql#where-the-credentials-are-kept) are.

### What changes for your application

- **Requests can't change the schema.** Tenant connections log in as the tenant's role, which owns no table, so `CREATE TABLE`, `ALTER TABLE` and `DROP TABLE` from a request fail with "permission denied" or "must be owner". **This is a behaviour change**: move request-time DDL into a tenant migration.
- **Tenant migrations run as the admin account**, on a connection of their own (`{connection}__admin`), as do the provisioning marker and maintenance state. Tables they create belong to the admin account and are granted to the tenant's role.
- **Tenant seeders run as the tenant's role**, as requests do.
- **Temporary tables are refused.** No tenant role is given `TEMPORARY`, and `tenants:doctor` reports one that holds it (granted by hand, say); `tenants:db-users` revokes it. Nothing in the package needs one. Temporary tables are planned with a per-tenant owner role; see the [roadmap](/project/roadmap).
- **The marker is read schema-qualified** (`public.tenant_provisioning`) everywhere, so a temporary table of that name can't stand in for it.
- **0.1.0-beta.6's text refusal stays**, as a second layer.

### What the server refuses

Checked on PostgreSQL 18.6 with the refusal switched off, sending each statement raw on a tenant connection (`part_1_statements_are_refused_by_the_server` in `tests/postgres_runtime_roles.rs`). The server refused all of these:

- `CREATE DATABASE`; `ALTER DATABASE … SET`, `RENAME` and `OWNER`, on another tenant's database, the central one and the tenant's own; `DROP DATABASE` on another tenant's and the central one; the same `ALTER`, `RENAME` and a `GRANT CONNECT` from a `DO` block;
- `CREATE ROLE`; `ALTER ROLE` on another tenant's login role and on the tenant's own group; granting its own group to another tenant's role;
- `ALTER SYSTEM`, `CREATE TABLESPACE`, `REASSIGN OWNED`, `CREATE EXTENSION dblink`;
- `pg_terminate_backend` on another tenant's and the central database's sessions ("permission denied to terminate process");
- `UPDATE` and `DELETE` on the marker, `DELETE FROM tenant_migrations`;
- `CREATE TEMPORARY TABLE`, `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, `TRUNCATE`.

What the server allowed: `ALTER ROLE CURRENT_USER SET …` and `… IN DATABASE … SET …`, `DROP OWNED BY CURRENT_USER` (it owns nothing, so it does nothing), and `ALTER ROLE CURRENT_USER PASSWORD …`. PostgreSQL lets any role change its own settings and password. These affect only that login role, and fail closed:

- **A changed password**: the stored one stops logging in, so the tenant's new connections fail. `tenants:doctor` reports it, and `tenants:db-users --rotate --repair --tenant=KEY` repairs it without the old password: the other login role gets a new password and becomes the stored one, and the changed role is given a password nothing stores and its sessions are ended. Plain `--rotate` refuses, changing nothing, and names `--repair`.
- **Its own settings** (`ALTER ROLE CURRENT_USER SET default_transaction_read_only = on`, say): `tenants:doctor` lists every setting on a tenant's login roles, and `tenants:db-users --rotate` resets both login roles' (`ALTER ROLE … RESET ALL`).

### Rotating passwords

`tenants:db-users --rotate` first logs in with the stored password. When it works, the idle login role gets a new password and becomes the stored one; the previous role keeps working, with its sessions, so connections other processes open meanwhile still log in. `--discard-old` then gives the previous role a password nothing stores and ends its sessions. Waiting for `readiness_revalidate_interval` before it changes nothing: a revalidated registration keeps its credential. A process moves to the stored role when its registration is replaced (a restart, an idle eviction) or when `--discard-old` ends the sessions it holds, after which its next connections log in with what's stored.

- **Until `--discard-old`, the previous role still works.** A process that registered the tenant before the rotation keeps logging in as it until it registers the tenant again, and sessions already open stay open. So a password that leaked is closed by `--discard-old`, not by `--rotate`.
- **Only when the server rejects the stored password** (invalid password: the tenant changed it, or an administrator let it expire, which the server reports the same way on purpose; see [Known limits](/project/known-limits)) does it take `--rotate --repair`, which discards it: the idle role gets a new password and becomes the stored one, and the changed role gets a password nothing stores and its sessions end at once. Plain `--rotate` refuses, changing nothing. `--repair` refuses when the stored password still logs in, so it never discards a working one.
- **Any other failure changes nothing**, with or without `--repair`: a connection limit, a timeout, the server out of reach, a login role or the group missing (see [Missing roles](#missing-roles)), or a stored password the application key can't decrypt. That last needs the key that encrypted it back, in `APP_KEY` or `APP_PREVIOUS_KEYS`.
- **Large objects** (`lo_create`, `lo_from_bytea`) belong to the login role whose session made them. `--rotate`, `--repair` and `--discard-old` give the previous login role's large objects to the group, so the next login role reads and removes them. They're moved before anything else changes, 1,000 to a transaction, so any number fits the server's lock table, and if they can't all be moved the command stops with the tenant still on its current role. One that the previous role's sessions make after a rotation is unreadable to the new role until `--discard-old`, which ends those sessions and moves it. Large objects the admin account owns, such as ones requests made before the switch to a role per tenant, aren't moved: see [Known limits](/project/known-limits). A login role can make nothing else that outlives its session, and no temporary objects at all.
- Each rotation resets both login roles' own settings (`ALTER ROLE … RESET ALL`), and finishes by logging in with what's stored.

### Missing roles

`tenants:doctor` reports a tenant whose group or login role is missing (dropped by hand, say), and fails. `tenants:db-users --tenant=KEY` makes them again: the stored login role with its stored password, the other with a random one nothing stores, the group with its database grants and both memberships, then grants what the database holds and logs in with what's stored. `--dry-run` names the roles it would make. `--rotate` and `--discard-old` refuse until they're back.

### Ending a tenant's sessions

The admin account holds no standing privileges of a tenant's roles. Having created them, it holds the `ADMIN`-only membership PostgreSQL 16 and later give a role's creator, which lets it change their passwords and drop them, and nothing else. To end a login role's sessions (`--discard-old`, the `--rotate` repair, dropping a tenant's database, undoing a half-made tenant), it grants itself membership in that role (`INHERIT TRUE, SET FALSE`), ends them, and revokes it.

- **A per-tenant lock** surrounds each of these, and creating, rotating, repairing, making missing roles again and dropping: a row in the central `tenant_database_user_locks` table, locked with `SELECT … FOR UPDATE` in a transaction on a connection of its own. Tenant roles can't reach it: they can't connect to the central database once it's [closed](#databases-every-role-can-connect-to), and hold no privilege on the table. Two processes acting on one tenant wait for each other, at most `migration_lock_timeout` (30 seconds by default), then fail with `PostgresTenantRoles`, naming the session that holds it, and change nothing. Each reads the tenant's stored role inside the lock, and finishes by logging in with what's stored. Deprovisioning removes the tenant's row. The lock's session exempts itself from `idle_in_transaction_session_timeout`. Its connection is taken out of the central pool, which opens another in its place, so **lock connections aren't bounded by the central pool's size**: see [Known limits](/project/known-limits).
- **A membership a crash leaves behind** (between the grant and the revoke) is cleared by the next of these on that tenant. `tenants:doctor` lists every one and fails; `tenants:doctor --revoke-admin-memberships` revokes them.

### Databases every role can connect to

PostgreSQL grants `CONNECT` on every new database to `PUBLIC`, which includes every tenant role. A tenant role can't use it from SQL (a session can't switch databases, and `dblink` needs a superuser to install), but whoever holds its password could connect there directly, if they can reach the server, and a tenant can set its own password. Tenant databases are closed when they're made. The others:

- **The central database.** When the admin account owns it, `tenants:db-users` revokes `PUBLIC`'s `CONNECT` on it, once, and `--dry-run` shows it. When another role owns it, `tenants:db-users` and `tenants:doctor` print the statement for that owner, or a superuser, to run: `REVOKE CONNECT ON DATABASE "app_central" FROM PUBLIC;`. Then grant `CONNECT` back to any role that needs it.
- **`postgres` and `template1`**, and any other database on the server. They usually belong to the bootstrap superuser, so only a superuser can revoke it: `REVOKE CONNECT ON DATABASE postgres, template1 FROM PUBLIC;`. That stops every role connecting to them that has `CONNECT` only through `PUBLIC`, so grant it back to the roles that need it (monitoring, backups, other applications) first. **Recommended, not required**: boot doesn't refuse without it. Some managed services don't let you run it. A server, or a cluster, used only by this application avoids the question.

`tenants:doctor` lists every database a tenant role can connect to besides its own, as a warning, without failing.

### What every tenant role can see

PostgreSQL lets every role read the system catalogs and statistics views, for every database on the server, and the package doesn't change that: revoking them from `PUBLIC` breaks clients, drivers and tools. From any tenant connection, SQL can list:

- **every database's name** (`pg_database`). Tenant databases are named `database_prefix` plus the tenant's key, so **this lists every tenant's key**. If a key is itself sensitive (a customer's name, say), use opaque keys;
- **every role's name and attributes** (`pg_roles`), not passwords;
- **every session on the server** (`pg_stat_activity`): its process ID, database, role and application name. Its client address, start time, state and query text only for the role's own sessions (checked on PostgreSQL 18.6);
- **each database's counters** (`pg_stat_database`): transactions, rows read and written, blocks read, deadlocks, temporary files.

It can't read another database's rows, tables or schema, or the central database's. A server, or a cluster, per application keeps other applications out of these lists; nothing on one server hides tenants from each other here.

### Functions that run as the admin account

Tenant migrations run as the admin account, so a `SECURITY DEFINER` routine a migration creates runs as the admin account, whoever calls it, and the admin account has `CREATEDB` and `CREATEROLE`. **If its `search_path` isn't pinned, a tenant that can create objects the routine searches can make it run SQL of the tenant's choosing as the admin account**: the routine looks names up (tables, functions, and types too) through the caller's `search_path`, and a session's temporary schema is searched first unless `pg_temp` is named, so a tenant with `TEMPORARY` could put a table, function or type of the same name there.

Three things stand in the way, each enough on its own for the attacks the reviews found:

1. **No tenant role is given `TEMPORARY`**, and no tenant role can create in a schema the admin account's routines search.
2. **The package checks every routine.** After every tenant migration run, and in `tenants:db-users` and `tenants:doctor`, it lists the `SECURITY DEFINER` routines the admin account owns in the tenant's database whose `search_path` doesn't end with `pg_temp`, as a schema of its own, reading the setting as the server does. `SET search_path = 'public, pg_temp'` (one quoted string) names a single schema called `public, pg_temp`, so it fails; `SET search_path = public, pg_temp` and `SET search_path = "public", "pg_temp"` pass. An element starting `pg_temp` anywhere but last fails too. It revokes `EXECUTE` on each from `PUBLIC` and the tenant's roles, and fails with an error naming each one and the fix.
3. **`EXECUTE` is default-deny** (above): a routine is executable by the tenant only after a grant run that checked it, so a migration run that fails before the check leaves nothing new callable.

The check runs on every `tenants:migrate`, with nothing pending too: a routine whose pin is removed later (by hand, say) loses the tenant's `EXECUTE` at the next run, which fails naming it, as `tenants:db-users` does.

The fix the error names:

```sql
ALTER FUNCTION add_note(text) SET search_path = public, pg_temp;
```

Put that in a tenant migration, after the one that creates the routine, or write the routine with it (`CREATE FUNCTION … SECURITY DEFINER SET search_path = public, pg_temp AS …`), and run `tenants:migrate`. Write the list unquoted, or quote each schema on its own. Inside the routine, qualify what it uses, tables and types alike (`public.notes`, `pg_catalog.text`), as well. Better still, don't use `SECURITY DEFINER` in a tenant database: its tables are already the tenant's.

### What it costs

Measured on PostgreSQL 18.6, on one local server, with the admin account an ordinary role with `CREATEDB` and `CREATEROLE` (`admin_membership_scales_to_2000_tenants` in `tests/postgres_runtime_roles.rs`, ignored by default; run with `--ignored --nocapture`). The 2,000-tenant column has 1,990 more tenants' roles, made as provisioning makes them, without databases. Medians, from two runs:

| | 10 tenants | 2,000 tenants |
|---|---|---|
| Provisioning a tenant: database, roles, one migration, grants | 107 ms, 108 ms | 151 ms, 161 ms |
| A new admin connection, then `SELECT 1` | 1.36 ms, 1.36 ms | 1.39 ms, 1.57 ms |

**Role statements slow as the tenant count grows**, because of the `ADMIN` memberships PostgreSQL 16 and later give a role's creator: the admin account holds one in every tenant role, 6,000 at 2,000 tenants. Timed one at a time with `psql` on the same server, a role statement took about 0.1 ms with no other tenants; at 2,000 tenants, `CREATE ROLE` took 0.4 to 0.9 ms, `GRANT` 7 to 14 ms, and ending a login role's sessions (grant, terminate, revoke) about 18 ms. Nothing was measured beyond 2,000 tenants, or on other hardware.

An earlier build that kept the admin account a standing `INHERIT` member of every login role took 208 ms to provision a tenant at 2,000 tenants, and 51 seconds to make the 1,990 tenants' roles, against 6.6 seconds now. That's why the membership is granted only around ending sessions.

## What a tenant connection's role can do

**This section is about PostgreSQL without [a role per tenant](#a-postgresql-role-per-tenant)** (`tenant_database_users` off, or before 0.1.0-beta.7). With it on, the server refuses these statements; see [What the server refuses](#what-the-server-refuses).

A tenant connection reaches only its own database's rows: PostgreSQL gives a connection no way to read or write a table in another database. **Server-wide statements aren't bound that way.** Tenant connections log in as the template connection's role, which usually also created every tenant database, so it owns them, and often owns the central database too. What that role may do on the server, a tenant connection may do, from any tenant request that runs SQL the attacker chooses (one SQL injection is enough):

| When the role… | a tenant connection can… |
|---|---|
| owns the tenant databases (it created them) | alter, rename or drop another tenant's database (`DROP DATABASE … WITH (FORCE)` ends its sessions first), change its settings, and grant or revoke `CONNECT` on it |
| owns the central database | the same to the central database |
| has `CREATEDB` | create databases |
| has `CREATEROLE` | create roles, and change other roles |
| is a superuser | do anything on the server |
| is any role | change its own defaults (`ALTER ROLE CURRENT_USER SET …`, or `… IN DATABASE`), which every later connection of the role takes, central ones included; change its own password (`ALTER ROLE CURRENT_USER PASSWORD …`), so every new connection with the old one fails, and the attacker holds a working password for the role; end the role's other sessions (`pg_terminate_backend`) |

None of these reads or writes another tenant's rows directly. A renamed database can, though, be served under another tenant's name: a tenant that [stores its database identity](/database/database-identity) is then refused (`DatabaseIdentityMismatch`), but an untracked one is served it.

At boot, the package logs a warning when this role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database, and `tenants:doctor` prints the same warning without failing. Provisioning needs `CREATEDB`, so the warning stays while tenant connections use the template's role. Turn on [a role per tenant](#a-postgresql-role-per-tenant) and it stops: tenant connections then log in as roles that have none of these.

### What the package refuses

Since 0.1.0-beta.6 the package reads every statement on a PostgreSQL tenant connection, and in [single-database mode](/single-database) every statement inside a tenant scope, and refuses with `OutsideTenantDatabase`:

- `CREATE`, `ALTER` or `DROP` of a `DATABASE`, `ROLE`, `USER`, `GROUP` or `TABLESPACE` (`CREATE USER MAPPING` too);
- `ALTER SYSTEM`, `REASSIGN OWNED` and `DROP OWNED`;
- `GRANT` and `REVOKE` of role membership, and of privileges `ON DATABASE` or `ON TABLESPACE`;
- a statement the package [can't read](/guide/how-isolation-works#statements-the-package-can-t-read): a control character, a character outside ASCII outside quotes, a `U&` string or name. (In single-database mode the write guard already refused these inside a tenant scope, with `UncheckedTenantWrite`, and still does.)

It finds them in any case, with comments or quoted names inside, in any statement of a call that sends several, and in prepared statements. `CREATE EXTENSION`, schemas, `DO` blocks, functions, and `GRANT` or `REVOKE` on tables, schemas and other objects inside the tenant's database aren't affected, so tenant migrations work as before.

**This is a text filter, a backstop, not a boundary.** It doesn't see:

- **SQL built at run time**: a `DO` block, or a function a tenant creates, that runs `EXECUTE 'ALTER DATABASE …'`, or `EXECUTE 'ALTER ROLE CURRENT_USER PASSWORD …'`. The refusal catches only the plain statement. Checked on PostgreSQL 18: from a `DO` block, the role's own password changes, so every new connection with the old password fails (the central connection's too, when it uses the same role), and the attacker holds a working password for the shared role. `DO` isn't refused on PostgreSQL, because tenant migrations use it. From such SQL the role can still rename databases it owns and change their settings and privileges, and change its own defaults and its own password. PostgreSQL refuses `CREATE DATABASE` and `DROP DATABASE` inside a function, so creating or dropping a database still needs a plain statement, which is refused.
- **Functions that act on the server**: `pg_terminate_backend` and `pg_cancel_backend` end or cancel the role's other sessions, in any database.
- **`dblink` and `postgres_fdw`**, if a superuser installed one in a tenant database: they open connections of their own, which the package never sees. Only a superuser can install them.

The tests `known_limit_a_do_block_runs_server_statements_unseen` and `known_limit_functions_act_on_the_server_unseen` in `tests/postgres_server_statements.rs` record this. They're ignored by design, and pass when run.

### Without a role per tenant

- **Have the central database owned by a role other than the one tenant connections use.** Then no tenant connection can alter, rename or drop it, however the SQL is written. For example, as a superuser, where `app` is the role your connections log in as and `app_central` is the central database:

  ```sql
  CREATE ROLE app_central_owner NOLOGIN;
  ALTER DATABASE app_central OWNER TO app_central_owner;
  -- Connected to app_central. Since PostgreSQL 15 the public schema belongs to the
  -- database's owner, so give the application back what it had through ownership.
  GRANT USAGE, CREATE ON SCHEMA public TO app;
  ```

  Tables `app` already created stay its own. Checked on PostgreSQL 18, with `app` an ordinary role with `CREATEDB`: afterwards `app` still creates tables in the central database, writes to the ones it had, and creates tenant databases, and altering, renaming or dropping the central database is refused by the server, from a `DO` block too. Try it on a copy first all the same.

  **What it protects: the central database only.** Other tenants' databases are still owned by the shared role, so a `DO` block on a tenant connection can still rename them or change their settings, and the shared role's password can still be changed from one. [A role per tenant](#a-postgresql-role-per-tenant) closes those.
- **Don't give the role `CREATEROLE` or superuser** while tenant connections use it. It needs `CREATEDB` to provision tenants. (With a role per tenant it needs `CREATEROLE`, and tenant connections don't use it.)
- **Store the database identity** ([Database identity](/database/database-identity)); the built-in tenant model does. A renamed or swapped database is then refused, never served to the wrong tenant.

Better: turn on [a role per tenant](#a-postgresql-role-per-tenant), on PostgreSQL 16 or later.

## The query guards

The guards read statements as PostgreSQL does: nested `/* */` comments, `"…"` identifiers, and dollar-quoted (`$$ … $$`) and escape (`E'…'`) strings. A dollar-quoted body is never read, so a `DO` block's or a function's SQL isn't seen. In single-database mode, a write to a tenant table that holds a dollar-quoted or escape string is refused, because the guard can't read past it reliably.

## Single-database mode

Experimental, as on every driver. PostgreSQL is the one driver where **row-level security is planned**, giving database-enforced isolation. Until then the package scopes at the application level only. See [Single-database mode](/single-database).
