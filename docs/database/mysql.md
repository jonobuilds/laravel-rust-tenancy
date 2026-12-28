# MySQL

## Introduction

On MySQL each tenant gets its own database on the template connection's server (the connection every tenant connection copies): `acme`'s is `tenant_acme`.

Turn on [a user per tenant](#a-mysql-user-per-tenant) and each tenant's connections log in as a MySQL user granted that tenant's database and nothing else, so the server refuses every other database, however the SQL is written. This is the supported setup. Without it, every tenant connection is the same user and the boundary is the package's own checks, which is [experimental](#isolation-between-tenants).

## Installing

Turn off the package's default features and enable `mysql`, with the framework's MySQL driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.7.0", default-features = false, features = ["database-mysql"] }
laravel-rust-tenancy = { version = "0.7.0-beta.2", default-features = false, features = ["mysql"] }
```

CI tests MySQL 8.4. **MariaDB isn't supported**: it shares the driver but not all of MySQL's SQL, so a `mariadb://` connection refuses to boot, and a MariaDB server behind a `mysql://` URL is refused when the package first talks to it.

## Tenant databases {#tenant-databases}

Each tenant's database is named `database_prefix` plus the tenant's key. Names are at most **64 characters**, MySQL's limit, checked before any SQL is built.

- **The central connection's user needs rights on the tenant databases**, to create and drop them. Grant them on the prefixed names only, with the `_` escaped, since in a grant `_` is a wildcard:

  ```sql
  CREATE USER 'app'@'%' IDENTIFIED BY '…';
  GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%';
  ```

  The central database needs a grant of its own.

### Naming the central database {#the-central-database}

- **Name the central database in the central connection's URL.** Without one there's no database to protect, so creating, migrating and dropping tenant databases are refused (`CentralDatabaseUnknown`). Entering tenants still works.
- **Don't give the central or template database the tenant prefix.** A central database called `tenant_app` is the database of the tenant `app`. The package [refuses such a tenant](#how-the-central-database-is-recognised), but keep the two apart anyway, and keep `app` in [`reserved_keys`](/reference/configuration).

## Giving each tenant its own user {#a-mysql-user-per-tenant}

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::{TenancyConfig, tenant_users};

let app = Application::configure()
    // The central table that holds each tenant's user and password, encrypted.
    .with_migrations(tenant_users::migrations())
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_database_users = true;
        // The host part of the accounts: where the application connects from.
        tenancy.mysql_tenant_user_host = "10.0.%".into();
    })
    .create();
```

With `tenant_database_users` on, each tenant database gets its own MySQL user, granted that database only, and the tenant's connections log in as it. So **the server itself refuses any other database**, the central one included, whatever the SQL: a qualified name, `USE`, a view, a stored routine, or `information_schema`, which lists only the databases a user can see.

On PostgreSQL the same switch gives each tenant [a role](/database/postgresql#a-postgresql-role-per-tenant).

A tenant with no user is refused with `MySqlTenantUsers`, never connected as the template's user. Turning the switch off again makes every tenant connection the template's user, silently; the accounts stay until you drop them.

### What the central user needs {#what-the-central-user-needs}

The central connection's user creates, alters and drops the tenant users, and passes on its privileges on the tenant databases:

```sql
GRANT CREATE USER ON *.* TO 'app'@'%';
GRANT ALL PRIVILEGES ON `tenant\_%`.* TO 'app'@'%' WITH GRANT OPTION;
```

`CREATE USER` is a server-wide privilege: it lets the central user create, alter and drop any account that doesn't hold `SYSTEM_USER` (MySQL 8.0.16 and later protect accounts that do, `root` among them). Keep administrative accounts on `SYSTEM_USER`, and keep the central user's credentials as safe as the root password.

You also need the `tenant_database_users` table, from `tenant_users::migrations()`, and an `APP_KEY`: each tenant's password is stored encrypted with it.

### Turning it on {#turning-it-on}

1. Grant the central user the privileges above.
2. Register `tenant_users::migrations()` and set `tenant_database_users = true`, as above. Deploy, and run `cargo run -- migrate`. It creates `tenant_database_users` and `tenant_database_user_locks`, which holds a [lock per tenant](#locks-tenants-can-t-take). Until that table exists, tenants are refused with `MySqlTenantUsers`, and nothing is provisioned or deprovisioned.
3. Give existing tenants their users. Read the dry run first:

   ```bash
   cargo run -- tenants:db-users --dry-run
   ```

   ```bash
   cargo run -- tenants:db-users
   ```

4. Run `cargo run -- tenants:doctor`, which lists any account without a working credential and any object the admin account still defines.

Until step 3 has run for a tenant, its requests are refused with `MySqlTenantUsers`. New tenants get their users when they're provisioned.

### Views, routines and triggers {#who-the-definer-is}

A view, routine, trigger or event runs with its definer's rights (`SQL SECURITY DEFINER`, MySQL's default), whoever calls it. So the boundary holds while everything in a tenant's database has the tenant's own account as its definer.

A tenant provisioned with the switch on has that already: its migrations run as its own account. A tenant provisioned before had its migrations run as the admin account (the central user). `tenants:db-users` makes each such object again with the tenant's account as definer, when it adopts the tenant and on every later run; `--dry-run` names them, and `tenants:doctor` lists any that remain.

With binary logging on, the server needs `log_bin_trust_function_creators` for the tenant's account to make functions and triggers, as it did for your migrations. See [How definers are changed](#how-definers-are-changed).

## Rotating passwords {#rotating-passwords}

```bash
cargo run -- tenants:db-users --rotate
```

```bash
cargo run -- tenants:db-users --discard-old
```

`--rotate` gives each user a new password, while the previous one keeps working (`RETAIN CURRENT PASSWORD`) for connections other processes open meanwhile. Once every process has registered the tenant again (after `readiness_revalidate_interval`, or a restart), `--discard-old` stops the previous password.

Rotating one tenant any number of times in one process is safe, and a rotation that fails leaves the tenant on its stored password: see [How rotation works](#how-rotation-works).

### Recovering a locked account {#recovering-a-locked-account}

```bash
cargo run -- tenants:db-users --rotate --repair --tenant=acme
```

The package **locks an account** (`ACCOUNT LOCK`) when the server refuses a new password, or the account accepts an empty one, and the command fails and says so. If the server can't be reached to try a rotated password, the account gets its stored one back instead. When the server rejects the stored password (the account is locked, or its password was changed outside the package), plain `--rotate` refuses, changing nothing, and names `--repair`.

`--repair` gives the account only a new password and **unlocks** it, and refuses when the stored password still logs in. It also unlocks an account you locked yourself, so suspend a tenant centrally, not by locking its account. An account that accepts an empty password is closed by plain `--rotate`, without `--repair`.

## Where the credentials are kept {#where-the-credentials-are-kept}

In the central `tenant_database_users` table: the tenant key, the user name, and the password **encrypted with the application key** (`laravel::crypt`). Decrypting also tries `APP_PREVIOUS_KEYS`, so rotating `APP_KEY` keeps them readable; rotate the passwords afterwards if the old key may be exposed.

Whoever can read the central database and the application key can log in as any tenant's user, as they can already as the template's user: protect both.

**Verify the server on the central and template connections.** The admin session reads each new tenant password from the server and, when it restores one, sends it back, on the central connection's settings. `ssl-mode=PREFERRED` or `REQUIRED` encrypts without checking the server's certificate, so a machine in the middle could read them: use `ssl-mode=VERIFY_IDENTITY` (with `ssl-ca` for a private CA), or a server on loopback or a Unix socket. The package doesn't check this on MySQL, as it does for [plaintext role passwords on PostgreSQL](/database/postgresql#laravel-cloud-and-neon).

## Running without a user per tenant {#isolation-between-tenants}

::: danger Without a user per tenant, one raw query can reach another tenant's data.
Every tenant connection logs in as the same user, which can name any tenant's database (`` SELECT … FROM `tenant_globex`.invoices ``), so one SQL injection in a tenant's request can read or write another tenant's rows. Turn on [a user per tenant](#a-mysql-user-per-tenant), or use PostgreSQL.
:::

A MySQL schema *is* a database, and a connection can name any database its user can reach; PostgreSQL's server refuses that, which is [why the two differ](/database/choosing-a-mode#who-enforces-the-boundary).

As a **backstop, not a boundary**, the package refuses (`OutsideTenantDatabase`) the statements it recognises as reaching another database: `USE`, database statements, names qualified with another database, SQL run from a string, and anything it can't read. See [What the backstop refuses](#what-the-backstop-refuses).

It can't prove a statement stays in the tenant's database. A stored routine, a view or a trigger defined elsewhere, or a form it doesn't know, isn't seen, and `information_schema` lists other tenants' columns (metadata, not rows). Nor does it see a connection from a database manager other than the application's: see [Connections](/database/connections#what-the-checks-don-t-see).

### Turning the backstop off {#the-sql-backstop}

With a user per tenant the backstop is redundant: the server enforces more than it can. It stays on by default, and `sql_backstop = false` turns it off, which avoids its false positives (it refuses some harmless statements, such as `PREPARE`). The application refuses to boot with `sql_backstop = false` unless per-tenant users are on and tenants are on MySQL.

## Running tenant migrations {#migrations-mysql-can-t-roll-back-schema-changes}

```bash
cargo run -- tenants:migrate
```

MySQL commits implicitly around `CREATE`, `ALTER` and `DROP`, so a tenant migration that fails after its first schema change leaves that change in place. It's **reported as partially applied**, never as pending or clean ([how](#partially-applied-migrations)):

- `tenants:migrate:status` prints `1 pending, 1 partially applied` and labels the migration `Partially applied`; `TenantMigrations::status` sets `partially_applied`.
- Later runs, `Tenants::provision` included, **refuse to go past it** with `TenancyError::PartiallyApplied`, and the tenant stays [not ready](/database/creating-and-removing-tenants#not-ready-tenants).

To repair one, look at what the migration changed, undo or finish it by hand, then delete its row and run again:

```sql
DELETE FROM tenant_migrations WHERE migration = '2026_12_02_000002_add_owner' AND status <> 'applied';
```

Keep MySQL migrations to one schema change each, so a failure leaves at most one thing to undo.

Two runs against one tenant take turns. A run waits at most [`migration_lock_timeout`](/reference/configuration) (30 seconds by default), then fails with `MigrationLockTimeout`, having migrated nothing, and names the session holding the lock. Run it again. See [The migration lock](#the-migration-lock).

## Choosing a collation for tenant keys {#collation-and-tenant-keys}

```sql
slug VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL UNIQUE
```

Tenant keys may hold `-` and `_`, which MySQL's default collation orders differently from their bytes. The package walks tenants in byte order, so **give your tenants table's key column a binary collation** (`utf8mb4_bin` or `ascii_bin`), so its unique index agrees with the walk.

`tenant_finder!` compares and orders keys with `CAST(… AS BINARY)`, and the `default-tenant` feature declares `tenants.key` with `utf8mb4_bin`. A finder you write by hand must order by bytes, or `ChunkOutOfOrder` stops every command that walks tenants.

## Single-database mode {#single-database-mode}

Single-database mode is experimental on every driver, and on MySQL **no database-enforced isolation is planned**. The package protects code that goes through it (`for_tenant()`, the model hooks, `TenantBound`, the write guard), and **can't stop a raw or unscoped query from reaching another tenant's rows**. See [Single-database mode](/single-database).

### Collation and the tenant column {#collation-and-the-tenant-column}

```sql
tenant_id VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL
```

With a `PAD SPACE` collation (`utf8mb4_unicode_ci`, `utf8mb4_general_ci`), `'acme'` equals `'acme '`. The package never writes such a value, but raw SQL could, so give the tenant column a binary collation. Valid keys are lowercase ASCII letters, digits, `_` and `-`, so under MySQL's default collations, which ignore case, two of them never compare equal.

## Under the hood

### Creating and dropping databases {#creating-and-dropping-databases}

`MySqlDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE` on the central connection, and checks existence in `information_schema.SCHEMATA`. Names are quoted with backticks; a validated name holds only ASCII letters, digits, `_` and `-`, so the quoting can't be escaped.

`DROP DATABASE` waits for transactions that hold locks on the database's tables, then drops it. Queries a request runs on the tenant's connection afterwards fail.

Each drop holds [the drop lock](/database/creating-and-removing-tenants#the-drop-lock), a `GET_LOCK` on the session that sends it. With a user per tenant it's also a row in the central `tenant_database_user_locks` table, and the `GET_LOCK` name is a keyed digest under `APP_KEY`, so a tenant can't work out a name to hold up another's drop.

A new tenant connection is checked once, with `SELECT DATABASE()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read, and checked again on an interval: see [Readiness](/database/creating-and-removing-tenants#readiness-is-per-process).

### How the central database is recognised {#how-the-central-database-is-recognised}

The package refuses a tenant whose database is the central or template database (`TenantIsCentral`, `ProtectedDatabase`). It compares names without regard to case, as MySQL does where `lower_case_table_names` is 1 or 2 (the default on macOS and Windows), and asks the server for the stored name. MariaDB behind a `mysql://` URL is detected by asking the server's `VERSION()`.

### How accounts are made {#how-accounts-are-made}

- **Provisioning** creates the user before anything connects as the tenant: `tenant_user_prefix` (`tnt_` by default) plus 12 random letters and digits, with a password the server generates (`IDENTIFIED BY RANDOM PASSWORD`, `generated_random_password_length` characters, 20 by default; a server set below 20 is refused), and `GRANT ALL PRIVILEGES ON` the tenant's database only (its `_` escaped, so the grant isn't a pattern). A run that's refused (an orphaned database, say) drops the user it made.
- **The password never appears in a statement.** The server generates it, on creation and on rotation, and returns it in a result row, so query listeners (`laravel::db::listen`), hooks and SQL logs never see it. It's stored encrypted with the application key, and hidden from `Debug`.
- **Account statements are never prepared.** `CREATE USER`, `ALTER USER`, `DROP USER` and `GRANT` are sent as text, on a connection of their own outside the pool, so none is executed again from a cached prepared statement. MySQL 9.7.4 and 8.4.13 both mishandle one prepared `ALTER USER … IDENTIFIED BY RANDOM PASSWORD RETAIN CURRENT PASSWORD` executed a third and fourth time: it returns a password the account doesn't accept, then leaves the account accepting an **empty password**. A security review found it: see [Security reviews](/project/security-reviews).
- **A new password is logged in with before it's stored.** After creating or rotating an account, the package opens a connection as it with the new password, and checks that an empty password is refused. If the server refuses the new password or accepts an empty one, the account is locked, the command fails and says so, and the stored password isn't changed. If a rotation can't reach the server to check, the account gets the stored password back and isn't locked. This needs the process to reach the server from a host `mysql_tenant_user_host` allows, as tenant connections do.
- **After any account statement fails**, the package checks whether the account accepts an empty password, and locks it if it does; the error says which. `tenants:doctor` lists every tenant whose account has no stored credential, an empty one, or accepts an empty password.
- **Tenant connections** are the template connection with the database, user and password swapped.
- **Deprovisioning** drops the database, then the user (with its grants) and its stored credentials. First it retires the credentials row, so a tenant made again under the key always gets a new user name, and a `DROP USER` that reaches the server late can't take its account. Dropping the user needs only its name, so it happens even when the stored password can't be decrypted (an `APP_KEY` replaced without `APP_PREVIOUS_KEYS`). If the user can't be dropped once the database has been, deprovisioning still finishes, logs an error, and says so in `DeprovisionReport::mysql_user_left`; `tenants:doctor` lists the account until deprovisioning again (`tenants:drop-database --tenant=KEY --force`) drops it, or `tenants:db-users --tenant=KEY` if the tenant has been made again. MySQL keeps a database-level grant when the database is dropped, so don't leave such an account behind.

### How definers are changed {#how-definers-are-changed}

`tenants:db-users` makes each view, routine, trigger and event in a tenant's database whose definer isn't the tenant's account again as that account: the definition is read as the admin account, and the object dropped and created again on a connection logged in as the tenant. A view is replaced in one statement. A trigger is dropped and made again with its table locked for writing.

**No row misses a trigger that's being made again.** The lock goes if the connection is lost, so the table first gets a second trigger, `tenancy_remaking_` and a digest, which refuses each write the first would have seen. It's dropped once the first is back. If making it fails twice, the command fails, and those writes are refused with "A trigger of this table is missing". Run `tenants:db-users --tenant=KEY` again: the second trigger holds the first one's statement. `tenants:doctor` lists it until then.

An object the admin account defines would let the tenant's account, which holds `ALL` on its own database, put a function of its own under it and read other tenants' databases with the admin account's rights, as a security review found: see [Security reviews](/project/security-reviews).

### How rotation works {#how-rotation-works}

- Passwords aren't derived from the application key: that would need a keyed hash the framework doesn't offer publicly, and every password would change with the key.

- **Before a password is set, stored or put back**, the package checks that it still holds the tenant's lock and that the stored password is the one it read. If another process has rotated it since, this one gives the account the stored password again, whichever process stored it, and fails.
- **After `--discard-old`**, the package logs in with the stored password. If the server refuses it, the discarded password was the stored one, left behind by a rotation that lost its lock, and the account is given it again.
- If the new password can't be stored, the stored one is made the account's password again (bound to a session variable and quoted by the server, so it never appears in a statement's text), and the command fails. The tenant keeps working on the stored password.
- Any failure to log in other than a rejected password (too many connections, the server out of reach), or a stored password the application key can't decrypt, changes nothing.

### Partially applied migrations {#partially-applied-migrations}

On MySQL the migrator records each migration as `running` before it starts, and `applied` only when it finishes. A migration that never reached `applied` is what `tenants:migrate:status` and `TenantMigrations::status` report as partially applied, and what later runs refuse to go past.

### Locks tenants can't take {#locks-tenants-can-t-take}

With per-tenant users on, a tenant's migration lock and its account lock are rows in the central `tenant_database_user_locks` table (from `tenant_users::migrations()`), locked with `SELECT … FOR UPDATE`. Tenant users hold no privilege on the central database, so no tenant can hold another's migrations or account changes back, as it could with `GET_LOCK`.

Creating, rotating, `--discard-old` and dropping a tenant's account take its lock, read the stored credential inside it, and finish by logging in with what's stored. Deprovisioning removes the tenant's rows.

### The migration lock {#the-migration-lock}

Runs against one tenant take turns through a lock held on a connection taken out of the pool.

- **Without per-tenant users**, the lock is `GET_LOCK`. Lock names are shared by the whole server and limited to 64 characters, so the name is derived from a hash of the tenant's database name. Because the names are server-wide, any session (another tenant's, through raw SQL) can take a tenant's lock, which is why the wait is bounded.
- **With a user per tenant**, the lock is the tenant's row in the central `tenant_database_user_locks` table, which tenant users can't reach.

### What the backstop refuses {#what-the-backstop-refuses}

On a MySQL tenant connection, the package refuses with `OutsideTenantDatabase`:

- `USE`, and statements that create, drop, alter or rename a database or schema;
- a name with three or more parts, a two-part name in a table position (after `FROM`, `JOIN`, `INTO`, `UPDATE`, `TABLE`, `HANDLER`, …) and a two-part name called as a function, unless the first part is the tenant's own database or `information_schema` (which the package's own queries read);
- any two-part name whose first part is another tenant's database (the prefix), the central or template database, or `mysql`, `sys` or `performance_schema`;
- SQL run from a string: `PREPARE`, `EXECUTE` and `DEALLOCATE` anywhere, and `DO` as a statement. `PREPARE s FROM '…'` names its tables only inside the string, so the backstop can't read them;
- `SHOW` naming another database with a one-part name: `SHOW TABLES FROM other`, `SHOW COLUMNS FROM notes FROM other` and the like (`SHOW … FROM` the tenant's own database is allowed);
- a NUL byte anywhere;
- anything the reader can't classify: control characters, characters outside ASCII outside quotes or inside backtick quotes, braces (`{OJ …}`), and the rest listed under [The query guards](#the-query-guards).

`information_schema` shows every schema the user can see: `SELECT … FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'tenant_globex'` lists another tenant's columns.

### The query guards {#the-query-guards}

The guards read statements as MySQL does:

- `--` starts a comment only before whitespace (`--1` is minus minus one), and `#` starts one too. `/* */` doesn't nest.
- Backticks quote identifiers, and `$` is an identifier character: `$$` is a name, not a quote.
- `INSERT` and `REPLACE` may omit `INTO`, and modifiers (`LOW_PRIORITY`, `IGNORE`, …) can sit before the table.

Some of MySQL's SQL depends on `sql_mode` or the server version: `"…"` is a string, or an identifier under `ANSI_QUOTES`; a backslash in a string is an escape unless `NO_BACKSLASH_ESCAPES`; `/*! … */` runs its content on some versions. The guards read such a statement every way it could be read. The central-connection rule watches the tables of every reading. In single-database mode, the write guard refuses a write to a tenant table that holds any of them, since it can't know which reading the server will use.

In single-database mode the write guard also refuses, on tenant tables: `||` and `XOR` (both are `OR` by default), `UPDATE a, b` and `UPDATE a JOIN b` (which write to every table named), `DELETE FROM a, b USING …`, update modifiers, and `REPLACE`.
