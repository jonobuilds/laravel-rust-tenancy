# SQLite <Badge type="warning" text="Experimental" /> {#sqlite}

## Introduction

On SQLite each tenant's database is a file of its own: `acme`'s is `tenant_acme.sqlite`, in a directory you choose. There's no database server to run, which makes it handy for development and tests.

Database per tenant on SQLite is experimental because SQLite has no server and no users, so the boundary between tenants is the package's own checks rather than the database's: see [Isolation between tenants](#isolation-between-tenants).

## Installing

Turn off the package's default features and enable `sqlite`, with the framework's SQLite driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.5.0", default-features = false, features = ["database-sqlite"] }
laravel-rust-tenancy = { version = "0.5.0-beta.1", default-features = false, features = ["sqlite"] }
```

## Choosing where tenant files live {#tenant-databases-are-files}

```rust
use std::path::PathBuf;

use laravel::config::database::ConnectionConfig;
use laravel::config::Config;
use laravel_rust_tenancy::TenancyConfig;

fn configure(config: &mut Config) {
    config.database.add_connection(
        "tenant_template",
        ConnectionConfig::new("sqlite:///var/lib/app/central.sqlite"),
    );
    config.section_mut::<TenancyConfig>().sqlite_directory =
        Some(PathBuf::from("/var/lib/app/tenants"));
}
```

Each tenant is one file, `{database_prefix}{key}.sqlite`, in **`TenancyConfig::sqlite_directory`**. It must be an absolute path to an existing directory, and the application refuses to boot without one.

The template connection (the connection every tenant connection copies) decides the driver and the pool settings; its own file isn't used for tenants. It must be an `sqlite:` URL to a file. These are refused, at boot and again when a tenant is entered:

- in-memory databases (`sqlite::memory:`, `mode=memory`), which can't hold a tenant;
- `mode=ro` and `immutable`;
- a custom VFS (`vfs=…`), which could put every tenant in one place;
- typed `SqliteConnectOptions`, which the package can't inspect for any of these.

The URL may set only a few options, such as `busy_timeout` and `synchronous`, and `journal_mode` only as `wal`. Anything else is refused with `UnsupportedTemplate`, so a typo can't slip through: see [Template options](#template-options) for the full list.

A tenant file is **made in write-ahead-logging (WAL) mode**, which SQLite keeps in the file, so every connection to it uses WAL, a tool's or the migrator's included. Tenant connections **never open a file in create mode**: a pool that reopens after the file is deleted fails rather than make a new, empty database.

## Isolation between tenants {#isolation-between-tenants}

::: warning Raw SQL isn't bounded by the database on SQLite.
Any connection can open, or `ATTACH`, any file the process can read, so the package's checks are the only boundary between tenants. If tenants must not be able to reach each other's data through raw SQL, use PostgreSQL, or MySQL with a user per tenant.
:::

The package keeps every query it makes, and every model and builder query, in the tenant's own file. On top of that:

- **The [path check](#the-path-check)** proves each tenant's file is a plain file inside `sqlite_directory`. It runs when a connection is registered, again on every scope entry, and by every new connection the pool opens.
- **A backstop** refuses, on tenant connections, `ATTACH`, `DETACH` and `VACUUM INTO`, and anything the reader can't classify (`OutsideTenantDatabase`).

Neither sees statements on a connection from a database manager other than the application's (see [Connections](/database/connections#what-the-checks-don-t-see)), or SQL that reaches other files another way.

## Running tenant migrations {#migrations}

```bash
cargo run -- tenants:migrate
```

Each tenant migration runs in a transaction with its row in `tenant_migrations`. SQLite rolls schema changes back with the transaction, so a migration that fails leaves nothing behind.

Two runs against one tenant take turns, across processes too. A run waits at most [`migration_lock_timeout`](/reference/configuration) (30 seconds by default), then fails with `MigrationLockTimeout`, having migrated nothing. SQLite doesn't say which connection holds a lock, so the error names the lock file. See [The migration lock](#the-migration-lock).

## Dropping a tenant {#dropping-a-tenant}

`Tenants::deprovision` and `tenants:drop-database` close this process's pools for the tenant, then delete the tenant's file and the files beside it.

On Unix, a connection that's already open keeps working on the deleted file until it closes. A request in flight during a drop can finish its queries, but what it writes goes nowhere: never to the central database or another tenant's. Later requests for the tenant fail with `TenantNotReady`.

## Running more than one process {#more-than-one-process}

Several processes (web servers, queue workers, `cargo run -- tenants:…` from a shell) can share one tenant directory. Each keeps its own pools and its own record of which tenants are ready.

When one process drops a tenant's file (and perhaps a new tenant takes the key and gets a new file), the others notice at their next scope entry for that tenant: the file isn't the one they registered, so they forget the connection and register again, which fails with `TenantNotReady` until the new file is provisioned. Writes between the drop and that entry, by a scope already running, go to the deleted file.

Writers to one file take turns (see [Limits](#limits)), and migrations of one tenant take turns through a lock file, across processes.

## Limits {#limits}

- One writer per tenant file at a time. Writers wait up to five seconds (Laravel Rust's default `busy_timeout`, which the template may change), then fail.
- Database names are at most **128 characters**, leaving room for the suffixes in a 255-byte file name.
- A tenant file named like the central file is refused, even in another directory: the central-database protection compares file names without their extension and without regard to case, the safe side. It also compares device and inode, so the central file reached through a symlink with another name is recognised.

## Single-database mode {#single-database-mode}

Single-database mode is experimental on every driver, and on SQLite **no database-enforced isolation is planned**. The package protects code that goes through it, and **can't stop a raw or unscoped query from reading or changing another tenant's rows**. In this mode it refuses `UPDATE OR REPLACE`, `INSERT OR REPLACE` and `REPLACE` on tenant tables, which can delete another tenant's conflicting row. See [Single-database mode](/single-database).

## Under the hood

### The path check {#the-path-check}

Before any file operation (create, open, check, delete) the package proves the path is a regular file inside the directory:

- the directory is canonicalised, and must still canonicalise to the same path each time, so a directory swapped for a symlink is refused;
- the file name is built from a validated key and a fixed suffix: one component, with no separator, `.` or `..`;
- an existing file must be a regular file, **not a symlink** (even one that points back inside), must have no other hard links, and must canonicalise to the expected path;
- a new file is created exclusively (`O_CREAT | O_EXCL`), which fails if anything is already at the path and never follows a symlink, so two concurrent creates can't both succeed;
- after connecting, `PRAGMA database_list` must report the expected canonical path for `main`;
- the first canonical form of `sqlite_directory` is kept for the life of the process: a symlink in the path repointed later is refused rather than followed.

Anything else is refused with `TenancyError::OutsideDirectory` or `SqliteDirectory`.

**The path is checked again after registration.** A registered tenant's path check runs again, with a comparison of the file's device and inode against the ones registered, every time a scope is entered, so a file swapped for a symlink, or deleted and created again, is never followed: the connection is forgotten and the tenant registered afresh. Every connection the pool opens also runs a statement that fails unless it opened the tenant's file, so a pool can't open a file swapped in between a check and its next connection.

### Template options {#template-options}

`laravel-rust` 0.3 parses SQLite URLs itself. It reads `mode`, `cache`, `journal_mode`, `synchronous`, `busy_timeout`, `foreign_keys` and `statement_cache_capacity`, and ignores any other parameter. The package accepts fewer, and refuses the rest at boot rather than let a template open tenant files differently from what it says. The template may set:

| Option | Accepted values | On tenant connections |
|---|---|---|
| `mode` | `rw`, `rwc` | no: a tenant file is never opened in create mode |
| `cache` | `private`, `shared` | no |
| `immutable` | `false`, `0` | no |
| `journal_mode` | `wal` only | always WAL |
| `synchronous` | `off`, `normal`, `full`, `extra` | yes |
| `busy_timeout` | a whole number of milliseconds, digits only | yes |

Values are matched exactly, in lowercase: `journal_mode=WAL` is refused. When an option is given twice, the last one counts, as in the framework. Any other option, or any other value, is refused (`UnsupportedTemplate`): `immutable` other than `false`, and `vfs`, which `laravel-rust` 0.2 read and 0.3 ignores, and `foreign_keys` and `statement_cache_capacity`, which tenant connections don't take from the template.

**`journal_mode` may only be `wal`** because every tenant file is made, opened and restored in WAL mode: a template asking for `delete`, `truncate`, `persist`, `memory` or `off` would disagree with every tenant file, and switching a file a pool has open out of WAL fails while other connections hold it. A restored file is put back in WAL mode before anything opens it, and tenant connections open files with write-ahead logging too.

### Deleting a tenant's files {#deleting-a-tenant-s-files}

`SqliteDatabaseManager::drop` deletes the `-wal`, `-shm` and `-journal` files, then the database file, then the migrator's lock files, checking each one first.

### Noticing a replaced file {#noticing-a-replaced-file}

At each scope entry, every process compares the tenant file's device and inode with the ones it registered. A different file means the tenant's file was dropped or replaced, so the process forgets its connection and registers the tenant again.

### The migration lock {#the-migration-lock}

Runs against one tenant take turns through a `BEGIN IMMEDIATE` transaction on a lock table, in a lock file beside the tenant's file (`tenant_acme.sqlite-lock`). The lock can't live in the tenant's own file: SQLite allows one writer per file, so a transaction held there would block the migrations' own writes. The lock file is checked like the database file, and the operating system releases the lock if the process dies.

### The drop lock {#the-drop-lock}

Making, removing, refreshing and restoring a tenant's file take turns through one more lock file in the tenants' directory (see [The drop lock](/database/creating-and-removing-tenants#the-drop-lock)). There are up to 64 of them, `{database_prefix}drops-00-lock` to `{database_prefix}drops-63-lock`, and each tenant always uses the same one. They stay: a lock file that's deleted while someone waits for it can end up with two owners, and one for every tenant there ever was would pile up. Tenants that share a file can wait for each other: for a large restore, or for a drop that waits for its own tenant's migration. They wait at most `migration_lock_timeout`.

### Counting connections {#counting-connections}

With no server, nothing can count a database's open connections. The test of pool eviction checks that the write-ahead log is gone instead, which SQLite removes when the last connection closes.

### The query guards {#the-query-guards}

The single-database write guard reads SQLite's quoting (`"…"`, `` `…` ``, `[…]`), its parameters (`$name`, `:name`, `@name`) and its unnested comments.
