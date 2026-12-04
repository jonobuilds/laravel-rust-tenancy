# MySQL

Enable the `mysql` feature, and the framework's MySQL driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-mysql"] }
laravel-rust-tenancy = { version = "0.2.0-beta.3", default-features = false, features = ["mysql"] }
```

CI tests MySQL 8.4. **MariaDB isn't supported**: it shares the driver but not all of MySQL's SQL. The application refuses to boot on a `mariadb://` connection, and a MariaDB server behind a `mysql://` URL is refused when the package first talks to it (it asks the server's `VERSION()`).

**Database per tenant on MySQL is supported with [a MySQL user per tenant](#a-mysql-user-per-tenant) (`tenant_database_users`, or `mysql_tenant_users`), and experimental without it.** Without it, every tenant connection logs in as one user and the isolation is the application's; read [Isolation between tenants](#isolation-between-tenants).

## A MySQL user per tenant

Turn on `tenant_database_users` (or `mysql_tenant_users`, its name before 0.1.0-beta.7, which still works on MySQL), and each tenant database gets its own MySQL user, granted that database and nothing else. The tenant's connection logs in as it, so **the server itself refuses any other database**, the central one included, whatever the SQL: a qualified name, `USE`, a view, a stored routine, `information_schema` (which lists only the databases a user can see). This is what makes MySQL database-per-tenant mode supported.

That holds while every view, routine, trigger and event in the tenant's database has the tenant's own account as its definer: such an object runs with its definer's rights (`SQL SECURITY DEFINER`, the default), whoever calls it. **Who the definer is:**

- **A tenant provisioned with the setting on**: its migrations run as its own account, so what they make has that account as definer.
- **A tenant adopted by `tenants:db-users`** (provisioned before the setting was on): its migrations ran as the admin account, the definer of what they made. Since 0.2.0-beta.3 `tenants:db-users` makes each such object again with the tenant's own account as definer when it adopts the tenant, and on every later run (`--dry-run` names them), and `tenants:doctor` lists any that remain. Before 0.2.0-beta.3 they kept the admin account as definer, and the tenant's account, which holds `ALL` on its own database, could put a function of its own under one and read other tenants' databases with the admin account's rights (R8-1: see the CHANGELOG's Security section). **Run `tenants:db-users` after upgrading.**

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::{TenancyConfig, mysql_users};

let app = Application::configure()
    // The central table that holds each tenant's user and password, encrypted.
    .with_migrations(mysql_users::migrations())
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.mysql_tenant_users = true;
        // The host part of the accounts: where the application connects from.
        tenancy.mysql_tenant_user_host = "10.0.%".into();
    })
    .create();
```

- **Provisioning** creates the user before anything connects as the tenant: `mysql_tenant_user_prefix` (`tnt_` by default) plus 12 random letters and digits, with a password the server generates (`IDENTIFIED BY RANDOM PASSWORD`, `generated_random_password_length` characters, 20 by default; a server set below 20 is refused), and `GRANT ALL PRIVILEGES ON` the tenant's database only (its `_` escaped, so the grant isn't a pattern). A run that's refused (an orphaned database, say) drops the user it made.
- **The password never appears in a statement.** The server generates it, on creation and on rotation, and returns it in a result row, so query listeners (`laravel::db::listen`), hooks and SQL logs never see it. It's stored encrypted with the application key, and hidden from `Debug`.
- **Account statements are never prepared.** `CREATE USER`, `ALTER USER`, `DROP USER` and `GRANT` are sent as text, on a connection of their own outside the pool, so none is executed again from a cached prepared statement. (MySQL 9.7.4 and 8.4.13 both mishandle one prepared `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD` executed a third and fourth time: it returns a password the account doesn't accept, then leaves the account accepting an **empty password**. Through 0.1.0-beta.4's first fix, that happened to a process rotating one tenant three or more times. See V5-2 on [Security reviews](/project/security-reviews).)
- **A new password is logged in with before it's stored.** After creating or rotating an account, the package opens a connection as it with the new password, and checks that an empty password is refused. If either check fails, the account is **locked** (`ACCOUNT LOCK`), the command fails and says so, and the stored password isn't changed. This needs the process to reach the server from a host `mysql_tenant_user_host` allows, as tenant connections do.
- **After any account statement fails**, the package checks whether the account accepts an empty password, and locks it if it does; the error says which. `tenants:doctor` lists every tenant whose account has no stored credential, an empty one, or accepts an empty password.
- **Tenant connections** are the template connection with the database, user and password swapped. A tenant with no user is refused with `MySqlTenantUsers` rather than connect as the template's user.
- **Deprovisioning** drops the database, then the user (with its grants) and its stored credentials. Dropping the user needs only its name, so it happens even when the stored password can't be decrypted (an `APP_KEY` replaced without `APP_PREVIOUS_KEYS`). If the user can't be dropped once the database has been, deprovisioning still finishes, logs an error, and says so in `DeprovisionReport::mysql_user_left`; `tenants:doctor` lists the account until deprovisioning again (`tenants:drop-database --tenant=KEY --force`) drops it. MySQL keeps a database-level grant when the database is dropped, so don't leave such an account behind.
- **Turning the setting off again** makes every tenant connection the template's user, silently. The accounts and their rows stay until you drop them.
- **Locks tenants can't take.** With per-tenant users on, a tenant's migration lock and its account lock are rows in the central `tenant_database_user_locks` table (`mysql_users::migrations()`, so run `migrate` after upgrading: until the table exists, tenants are refused with `MySqlTenantUsers`, and nothing is provisioned or deprovisioned), locked with `SELECT … FOR UPDATE`. Tenant users hold no privilege on the central database, so no tenant can hold another's migrations or account changes back, as it could with `GET_LOCK` (see [Migrations](#migrations-mysql-can-t-roll-back-schema-changes)). Creating, rotating, `--discard-old` and dropping a tenant's account take its lock, read the stored credential inside it, and finish by logging in with what's stored. Deprovisioning removes the tenant's rows.
- **`tenants:db-users`** creates users for tenants provisioned before the setting was on, and makes each view, routine, trigger and event in a tenant's database whose definer isn't the tenant's account again as that account: the definition read as the admin account, the object dropped and created again on a connection logged in as the tenant (a view replaced in one statement, a trigger with its table locked for writing meanwhile). A server with binary logging on needs `log_bin_trust_function_creators` for the tenant's account to make functions and triggers, as it did for the admin account's migrations. `--rotate` gives each user a new password; the previous one keeps working (`RETAIN CURRENT PASSWORD`), so connections other processes open meanwhile still log in. Once every process has registered the tenant again (after `readiness_revalidate_interval`, or a restart), `--discard-old` stops the previous one. Rotating one tenant any number of times in one process is safe.
  - If the new password can't be stored, the stored one is made the account's password again (bound to a session variable and quoted by the server, so it never appears in a statement's text), and the command fails. The tenant keeps working on the stored password, however many rotations fail in a row.
  - When the server rejects the stored password (the account was locked by a failed check, or its password was changed outside the package), plain `--rotate` refuses, changing nothing, and names `--rotate --repair`. `--repair` discards the previous password, gives the account only the new one, and **unlocks** it. That's how to recover an account the package locked. It also unlocks an account you locked yourself, so suspend a tenant centrally rather than by locking its account. `--repair` refuses when the stored password still logs in.
  - An account that accepts an empty password is open to anyone, so plain `--rotate` closes it the same way, without `--repair`.
  - Any other failure to log in (too many connections, the server out of reach), or a stored password the application key can't decrypt, changes nothing.

### Where the credentials are kept

In the central `tenant_database_users` table: the tenant key, the user name, and the password **encrypted with the application key** (`laravel::crypt`). Decrypting also tries `APP_PREVIOUS_KEYS`, so rotating `APP_KEY` keeps them readable; rotate the passwords afterwards if the old key may be exposed. They aren't derived from the application key: that would need a keyed hash the framework doesn't offer publicly, and every password would change with the key. Whoever can read the central database and the application key can log in as any tenant's user, as they can already as the template's user: protect both.

### What the central user needs

The central connection's user creates, alters and drops the tenant users, and passes on its privileges on the tenant databases:

```sql
GRANT CREATE USER ON *.* TO 'app'@'%';
GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%' WITH GRANT OPTION;
```

`CREATE USER` is a server-wide privilege: it lets the central user create, alter and drop any account that doesn't hold `SYSTEM_USER` (MySQL 8.0.16 and later protect accounts that do, `root` among them). Keep administrative accounts on `SYSTEM_USER`, and keep the central user's credentials as safe as the root password.

### The SQL backstop

With per-tenant users the package's [backstop](#isolation-between-tenants) is redundant: the server enforces more than it can. It stays on by default, and `sql_backstop = false` turns it off, which avoids its false positives (it refuses some harmless statements, such as `PREPARE`). The application refuses to boot with `sql_backstop = false` unless `mysql_tenant_users` is on and tenants are on MySQL.

## Isolation between tenants

This section is about MySQL **without** `mysql_tenant_users`.

Every tenant connection is the template connection with its database swapped, so **every tenant connection logs in as the same MySQL user**. With the grant below, that user can reach every tenant's database. A MySQL schema *is* a database, and a connection can name any database its user can reach (`` SELECT … FROM `tenant_globex`.invoices ``), so **one shared user gives no isolation between tenants at the database level**: one raw query, or one SQL injection, in a tenant's request can read or write another tenant's data. On PostgreSQL the server refuses cross-database references, which is why only PostgreSQL's database-per-tenant mode is marked supported (for rows: server-wide statements have [a limit of their own](/database/postgresql#what-a-tenant-connection-s-role-can-do)).

As a **backstop, not a boundary**, the package reads each statement on a MySQL tenant connection and refuses (`OutsideTenantDatabase`):

- `USE`, and statements that create, drop, alter or rename a database or schema;
- a name with three or more parts, a two-part name in a table position (after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE`, `HANDLER`, …) and a two-part name called as a function, unless the first part is the tenant's own database or `information_schema` (which the package's own queries read);
- any two-part name whose first part is another tenant's database (the prefix), the central or template database, or `mysql`, `sys` or `performance_schema`;
- SQL run from a string: `PREPARE`, `EXECUTE` and `DEALLOCATE` anywhere, and `DO` as a statement. `PREPARE s FROM '…'` names its tables only inside the string, so the backstop can't read them;
- `SHOW` naming another database with a one-part name: `SHOW TABLES FROM other`, `SHOW COLUMNS FROM notes FROM other` and the like (`SHOW … FROM` the tenant's own database is allowed);
- a NUL byte anywhere;
- anything the reader can't classify: control characters, characters outside ASCII outside quotes or inside backtick quotes, braces (`{OJ …}`), and the rest listed under [The query guards](#the-query-guards).

It can't prove a statement stays in the tenant's database: a stored routine, a view or a trigger defined elsewhere, or a form it doesn't know, isn't seen, and `information_schema` shows every schema the user can see: `SELECT … FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'tenant_globex'` lists another tenant's columns (metadata, not rows). It also doesn't see statements on the raw `SQLx` pool from `AnyConnection::typed()` (see [Connections](/database/connections#what-the-checks-don-t-see)). [A MySQL user per tenant](#a-mysql-user-per-tenant) makes the boundary the server's: if tenants must not be able to reach each other's data through raw SQL, turn it on, or use PostgreSQL.

## The central database

- **Name the central database in the central connection's URL.** A MySQL connection without one has no database for the package to protect, so it refuses to create, migrate or drop any tenant database (`CentralDatabaseUnknown`) until the URL names one. Entering tenants still works.
- **Don't name the central (or template) database with the tenant prefix.** With the prefix `tenant_`, a central database called `tenant_app` is the database of the tenant `app`. The package refuses such a tenant (`TenantIsCentral`, `ProtectedDatabase`), comparing names without regard to case, as MySQL does where `lower_case_table_names` is 1 or 2 (the default on macOS and Windows), and asking the server for the stored name. Keep the two apart anyway, and keep `app` and the like in [`reserved_keys`](/reference/configuration).

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key. Names are at most **64 characters**, MySQL's limit, checked before any SQL is built, and quoted with backticks. A validated name holds only ASCII letters, digits, `_` and `-`, so the quoting can't be escaped.
- `MySqlDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE` on the central connection, and checks existence in `information_schema.SCHEMATA`. Give the central connection's user rights on the prefixed databases only. In a grant, `_` is a wildcard, so escape it:

  ```sql
  CREATE USER 'app'@'%' IDENTIFIED BY '…';
  GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%';
  ```

  The central database itself needs its own grant.
- `DROP DATABASE` waits for transactions that hold locks on the database's tables, then drops it. Queries a request runs on the tenant's connection afterwards fail.
- A new tenant connection is checked once, with `SELECT DATABASE()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read, and checked again on an interval: see [Readiness](/database/creating-and-removing-tenants#readiness-is-per-process).

## Migrations: MySQL can't roll back schema changes

MySQL commits implicitly around `CREATE`, `ALTER` and `DROP`. A tenant migration that fails after its first schema change leaves that change in place, whatever the transaction around it.

So on MySQL the migrator records each migration as `running` before it starts, and `applied` only when it finishes. A migration that failed is **reported as partially applied**, never as pending or clean:

- `tenants:migrate:status` prints `1 pending, 1 partially applied` and labels the migration `Partially applied`; `TenantMigrations::status` sets `partially_applied`.
- Later runs, including `Tenants::provision`, **refuse to go past it** with `TenancyError::PartiallyApplied`, and the tenant stays [not ready](/database/creating-and-removing-tenants#not-ready-tenants).

To repair one: look at what the migration changed, undo or finish it by hand, then delete its row and run again:

```sql
DELETE FROM tenant_migrations WHERE migration = '2026_12_02_000002_add_owner' AND status <> 'applied';
```

Keep MySQL migrations to one schema change each, so a failure leaves at most one thing to undo.

Runs against one tenant take turns through a lock held on a connection taken out of the pool. The wait is finite: after [`migration_lock_timeout`](/reference/configuration) (30 seconds by default) the run fails with `MigrationLockTimeout`, having migrated nothing, naming the session that holds the lock. Run it again.

- **Without per-tenant users**, the lock is `GET_LOCK`. Lock names are shared by the whole server and limited to 64 characters, so the name is derived from a hash of the tenant's database name. Because the names are server-wide, any session (another tenant's, through raw SQL) can take a tenant's lock.
- **With [a user per tenant](#a-mysql-user-per-tenant)**, the lock is the tenant's row in the central `tenant_database_user_locks` table, locked with `SELECT … FOR UPDATE`, which tenant users can't reach.

## Collation and tenant keys

Tenant keys may hold `-` and `_`, which MySQL's default collation orders differently from their bytes. The package walks tenants in byte order, so `tenant_finder!` compares and orders keys with `CAST(… AS BINARY)`, and the `default-tenant` feature declares `tenants.key` with `utf8mb4_bin`. **Give your own tenants table's key column a binary collation too** (`utf8mb4_bin` or `ascii_bin`), so its unique index agrees with the walk; a finder you write by hand must order by bytes, or `ChunkOutOfOrder` stops every command that walks tenants.

## Collation and the tenant column

Comparisons follow the column's collation, and MySQL's defaults ignore case. Tenant keys are lowercase ASCII letters, digits, `_` and `-`, so **two valid keys never compare equal**. But with a `PAD SPACE` collation (`utf8mb4_unicode_ci`, `utf8mb4_general_ci`), `'acme'` equals `'acme '`. The package never writes such a value, but raw SQL could. In single-database mode, give the tenant column a binary collation:

```sql
tenant_id VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL
```

## The query guards

The guards read statements as MySQL does:

- `--` starts a comment only before whitespace (`--1` is minus minus one), and `#` starts one too. `/* */` doesn't nest.
- Backticks quote identifiers, and `$` is an identifier character: `$$` is a name, not a quote.
- `INSERT` and `REPLACE` may omit `INTO`, and modifiers (`LOW_PRIORITY`, `IGNORE`, …) can sit before the table.

Some of MySQL's SQL depends on `sql_mode` or the server version: `"…"` is a string, or an identifier under `ANSI_QUOTES`; a backslash in a string is an escape unless `NO_BACKSLASH_ESCAPES`; `/*! … */` runs its content on some versions. The guards read such a statement every way it could be read. The central-connection rule watches the tables of every reading. In single-database mode, the write guard refuses a write to a tenant table that holds any of them, since it can't know which reading the server will use.

In single-database mode the write guard also refuses, on tenant tables: `||` and `XOR` (both are `OR` by default), `UPDATE a, b` and `UPDATE a JOIN b` (which write to every table named), `DELETE FROM a, b USING …`, update modifiers, and `REPLACE`.

## Single-database mode

Experimental, as on every driver. On MySQL, **no database-enforced isolation is planned**: the package scopes at the application level only. It protects code that goes through the package (`for_tenant()`, the model hooks, `TenantBound`, the write guard), and **can't stop a raw or unscoped query from reading or changing another tenant's rows**. If tenants must not be able to reach each other's data, use a database per tenant. See [Single-database mode](/single-database).
