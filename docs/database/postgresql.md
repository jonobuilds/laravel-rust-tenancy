# PostgreSQL

PostgreSQL is the default driver: the `postgres` feature is on unless you turn default features off.

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.5", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.7"
```

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key: `tenant_acme`. Names are at most **63 bytes**, PostgreSQL's identifier limit, checked before any SQL is built.
- `PostgresDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE … WITH (FORCE)` on the central connection, so its role needs `CREATEDB`. `WITH (FORCE)` ends other sessions on the database being dropped, but only those the central role may signal: another role's session (an autovacuum worker, a monitoring tool) fails the drop with "permission denied to terminate process". The manager then tries again, five times over about 1.5 seconds, and returns the error if the session is still there. MySQL waits for other sessions instead, and SQLite removes the file regardless, so they don't need this.
- The template is a `postgres://` URL or typed `PgConnectOptions`. A URL with a `dbname` parameter is refused: `SQLx` applies it after the path, so every tenant would reach the template's database.
- A new tenant connection is checked once, with `SELECT current_database()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. PostgreSQL rolls schema changes back with the transaction, so a migration that fails leaves nothing behind, and the next run retries it.

Runs against one tenant take turns through a session-level **advisory lock** (`pg_advisory_lock`), held on a connection taken out of the pool. Advisory locks belong to a database, so each tenant has its own.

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
- **The template connection's role (the admin account) needs `CREATEDB` and `CREATEROLE`**, and need not be a superuser. Boot checks both. The admin account creates and drops tenant databases and roles, owns every tenant database, table and marker, and runs tenant migrations.
- **The `tenant_database_users` table** in the central database (`mysql_users::migrations()`), and an `APP_KEY`: passwords are stored encrypted with it.

### Setting it up

1. Give the template connection's role `CREATEROLE`, as a superuser: `ALTER ROLE app CREATEROLE;`, where `app` is the role your connections log in as. It already has `CREATEDB`.
2. Register `mysql_users::migrations()`, set `tenant_database_users = true`, deploy, and run `migrate`.
3. Run `tenants:db-users --dry-run`, read it, then `tenants:db-users`. For each tenant without roles it creates them and grants them what the tenant's database holds. **It also closes the central database** (below): with `--dry-run` it prints the statement it would run.
4. Run `tenants:doctor`. It lists every database a tenant role can still connect to besides its own; see [Databases every role can connect to](#databases-every-role-can-connect-to).

Until step 3 has run for a tenant, its requests are refused with `PostgresTenantRoles`: a tenant with no role is never served as the admin account. Provisioning makes new tenants' roles itself.

### The roles

Each tenant gets three roles, named `mysql_tenant_user_prefix` (1 to 18 characters here) plus 12 random letters and digits:

| Role | Attributes | What it holds |
|---|---|---|
| The group role, `tnt_x` | `NOLOGIN`, no other attributes | `CONNECT` on its own database. In it: `USAGE` on its schemas; `SELECT`, `INSERT`, `UPDATE` and `DELETE` on tables; `USAGE` and `SELECT` on sequences; `EXECUTE` on routines; `SELECT` only on the provisioning marker; nothing on `tenant_migrations`. `TEMPORARY` only with `tenant_temporary_tables` |
| Two login roles, `tnt_x_1` and `tnt_x_2` | `LOGIN INHERIT`, no other attributes | Membership in the group. Tenant connections log in as the stored one; the other has a random password nothing stores. Rotation alternates between them |

`CONNECT` and `TEMPORARY` on each tenant database are revoked from `PUBLIC`, and `CREATE` on its `public` schema. Default privileges are set, so tables a later migration creates are granted the same way.

**Passwords** are 40 random letters and digits (`laravel::str::random`, the operating system's secure generator). The server is sent a SCRAM-SHA-256 verifier computed by the package, never the password, so no statement, query listener or server log holds it. A new password is logged in with before it's stored. They're kept in the central `tenant_database_users` table, encrypted with the application key, as [MySQL's](/database/mysql#where-the-credentials-are-kept) are.

### What changes for your application

- **Requests can't change the schema.** Tenant connections log in as the tenant's role, which owns no table, so `CREATE TABLE`, `ALTER TABLE` and `DROP TABLE` from a request fail with "permission denied" or "must be owner". **This is a behaviour change**: move request-time DDL into a tenant migration.
- **Tenant migrations run as the admin account**, on a connection of their own (`{connection}__admin`), as do the provisioning marker and maintenance state. Tables they create belong to the admin account and are granted to the tenant's role.
- **Tenant seeders run as the tenant's role**, as requests do.
- **Temporary tables are refused** unless `tenant_temporary_tables` is on. Nothing in the package needs one.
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

- **A changed password**: the stored one stops logging in, so the tenant's new connections fail. `tenants:doctor` reports it, and `tenants:db-users --rotate --tenant=KEY` repairs it without the old password: the other login role gets a new password and becomes the stored one, and the changed role is given a password nothing stores and its sessions are ended.
- **Its own settings** (`ALTER ROLE CURRENT_USER SET default_transaction_read_only = on`, say): `tenants:doctor` lists every setting on a tenant's login roles, and `tenants:db-users --rotate` resets both login roles' (`ALTER ROLE … RESET ALL`).

### Rotating passwords

`tenants:db-users --rotate` gives the idle login role a new password and makes it the stored one; the previous role keeps working, with its sessions, so connections other processes open meanwhile still log in. Once every process has registered the tenant again (after `readiness_revalidate_interval`, or a restart), `--discard-old` gives the previous role a password nothing stores and ends its sessions.

### Ending a tenant's sessions

The admin account holds no standing privileges of a tenant's roles. Having created them, it holds the `ADMIN`-only membership PostgreSQL 16 and later give a role's creator, which lets it change their passwords and drop them, and nothing else. To end a login role's sessions (`--discard-old`, the `--rotate` repair, dropping a tenant's database, undoing a half-made tenant), it grants itself membership in that role (`INHERIT TRUE, SET FALSE`), ends them, and revokes it.

- **A per-tenant lock** surrounds each of these, and creating and rotating: a session-level advisory lock (`pg_advisory_lock`) on a connection of its own, as the [migration lock](#migrations), keyed by the tenant's group role in the admin connection's database. Two processes acting on one tenant wait for each other, at most `migration_lock_timeout` (30 seconds by default), then fail with `PostgresTenantRoles`.
- **A membership a crash leaves behind** (between the grant and the revoke) is cleared by the next of these on that tenant. `tenants:doctor` lists every one and fails; `tenants:doctor --revoke-admin-memberships` revokes them.

### Databases every role can connect to

PostgreSQL grants `CONNECT` on every new database to `PUBLIC`, which includes every tenant role. A tenant role can't use it from SQL (a session can't switch databases, and `dblink` needs a superuser to install), but whoever holds its password could connect there directly, if they can reach the server, and a tenant can set its own password. Tenant databases are closed when they're made. The others:

- **The central database.** When the admin account owns it, `tenants:db-users` revokes `PUBLIC`'s `CONNECT` on it, once, and `--dry-run` shows it. When another role owns it, `tenants:db-users` and `tenants:doctor` print the statement for that owner, or a superuser, to run: `REVOKE CONNECT ON DATABASE "app_central" FROM PUBLIC;`. Then grant `CONNECT` back to any role that needs it.
- **`postgres` and `template1`**, and any other database on the server. They usually belong to the bootstrap superuser, so only a superuser can revoke it: `REVOKE CONNECT ON DATABASE postgres, template1 FROM PUBLIC;`. That stops every role connecting to them that has `CONNECT` only through `PUBLIC`, so grant it back to the roles that need it (monitoring, backups, other applications) first. **Recommended, not required**: boot doesn't refuse without it. Some managed services don't let you run it. A server, or a cluster, used only by this application avoids the question.

`tenants:doctor` lists every database a tenant role can connect to besides its own, as a warning, without failing.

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

Experimental, as on every driver. PostgreSQL is the one driver where **row-level security is planned for 0.2**, giving database-enforced isolation. Until then the package scopes at the application level only. See [Single-database mode](/single-database).
