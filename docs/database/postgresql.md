# PostgreSQL

PostgreSQL is the default driver: the `postgres` feature is on unless you turn default features off.

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.5", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.6"
```

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key: `tenant_acme`. Names are at most **63 bytes**, PostgreSQL's identifier limit, checked before any SQL is built.
- `PostgresDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE … WITH (FORCE)` on the central connection, so its role needs `CREATEDB`. `WITH (FORCE)` ends other sessions on the database being dropped, but only those the central role may signal: another role's session (an autovacuum worker, a monitoring tool) fails the drop with "permission denied to terminate process". The manager then tries again, five times over about 1.5 seconds, and returns the error if the session is still there. MySQL waits for other sessions instead, and SQLite removes the file regardless, so they don't need this.
- The template is a `postgres://` URL or typed `PgConnectOptions`. A URL with a `dbname` parameter is refused: `SQLx` applies it after the path, so every tenant would reach the template's database.
- A new tenant connection is checked once, with `SELECT current_database()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. PostgreSQL rolls schema changes back with the transaction, so a migration that fails leaves nothing behind, and the next run retries it.

Runs against one tenant take turns through a session-level **advisory lock** (`pg_advisory_lock`), held on a connection taken out of the pool. Advisory locks belong to a database, so each tenant has its own.

## What a tenant connection's role can do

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

At boot, the package logs a warning when this role is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central database, and `tenants:doctor` prints the same warning without failing. **It isn't a misconfiguration you can fix today**: provisioning needs `CREATEDB`, and tenant connections use the template's role until the runtime role arrives. The one change worth making now is the central database's owner, below; the rest of the warning stays until then.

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

### What to do until the runtime role

- **Have the central database owned by a role other than the one tenant connections use.** Then no tenant connection can alter, rename or drop it, however the SQL is written. For example, as a superuser, where `app` is the role your connections log in as and `app_central` is the central database:

  ```sql
  CREATE ROLE app_central_owner NOLOGIN;
  ALTER DATABASE app_central OWNER TO app_central_owner;
  -- Connected to app_central. Since PostgreSQL 15 the public schema belongs to the
  -- database's owner, so give the application back what it had through ownership.
  GRANT USAGE, CREATE ON SCHEMA public TO app;
  ```

  Tables `app` already created stay its own. Checked on PostgreSQL 18, with `app` an ordinary role with `CREATEDB`: afterwards `app` still creates tables in the central database, writes to the ones it had, and creates tenant databases, and altering, renaming or dropping the central database is refused by the server, from a `DO` block too. Try it on a copy first all the same.

  **What it protects: the central database only.** Other tenants' databases are still owned by the shared role, so a `DO` block on a tenant connection can still rename them or change their settings, and the shared role's password can still be changed from one. The runtime role closes those.
- **Don't give the role `CREATEROLE` or superuser.** It needs `CREATEDB` to provision tenants.
- **Store the database identity** ([Database identity](/database/database-identity)); the built-in tenant model does. A renamed or swapped database is then refused, never served to the wrong tenant.

**Planned for the next feature release:** a separate runtime role for tenant connections, without `CREATEDB` and owning no database, so the server refuses these statements whatever SQL reaches it. See the [roadmap](/project/roadmap).

## The query guards

The guards read statements as PostgreSQL does: nested `/* */` comments, `"…"` identifiers, and dollar-quoted (`$$ … $$`) and escape (`E'…'`) strings. A dollar-quoted body is never read, so a `DO` block's or a function's SQL isn't seen. In single-database mode, a write to a tenant table that holds a dollar-quoted or escape string is refused, because the guard can't read past it reliably.

## Single-database mode

Experimental, as on every driver. PostgreSQL is the one driver where **row-level security is planned for 0.2**, giving database-enforced isolation. Until then the package scopes at the application level only. See [Single-database mode](/single-database).
