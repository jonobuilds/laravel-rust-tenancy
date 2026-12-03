# SQLite

Enable the `sqlite` feature, and the framework's SQLite driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.2.0", default-features = false, features = ["database-sqlite"] }
laravel-rust-tenancy = { version = "0.2.0-beta.2", default-features = false, features = ["sqlite"] }
```

**Database per tenant on SQLite is experimental: application-level isolation.** Read [Isolation between tenants](#isolation-between-tenants) before relying on it.

## Isolation between tenants

SQLite has no server and no users: any connection can open, or `ATTACH`, any file the process can read. **The boundary between tenants is the package's own checks**: the [path check](#the-path-check), run when a connection is registered, again on every scope entry, and by every new connection the pool opens; and a backstop that refuses, on tenant connections, `ATTACH`, `DETACH` and `VACUUM INTO`, and anything the reader can't classify (`OutsideTenantDatabase`). It doesn't see statements on the raw `SQLx` pool from `AnyConnection::typed()` (see [Connections](/database/connections#what-the-checks-don-t-see)), or SQL that reaches other files another way. If tenants must not be able to reach each other's data through raw SQL, use PostgreSQL.

## Tenant databases are files

Each tenant is one file, `{database_prefix}{key}.sqlite`, in **`TenancyConfig::sqlite_directory`**. It must be an absolute path to an existing directory, and the application refuses to boot without one.

The template connection decides the driver and the pool settings. Its own file isn't used for tenants. It must be an `sqlite:` URL to a file. These are refused, at boot and again when a tenant is entered:

- in-memory databases (`sqlite::memory:`, `mode=memory`), which can't hold a tenant;
- `mode=ro` and `immutable`;
- a custom VFS (`vfs=…`), which could put every tenant in one place;
- typed `SqliteConnectOptions`, which the package can't inspect for any of these.

`laravel-rust` 0.2.0 parses SQLite URLs with `SQLx` 0.9, which accepts `mode`, `cache`, `immutable` and `vfs`, plus `journal_mode`, `synchronous` and `busy_timeout`, which the framework applies itself; none of the last three changes where a connection goes. The template may set:

| Option | Accepted values | On tenant connections |
|---|---|---|
| `mode` | `rw`, `rwc` | no: a tenant file is never opened in create mode |
| `cache` | `private`, `shared` | no |
| `immutable` | `false`, `0` | no |
| `journal_mode` | `wal` only | always WAL |
| `synchronous` | `off`, `normal`, `full`, `extra` | yes |
| `busy_timeout` | a whole number of milliseconds, digits only | yes |

Values are matched exactly, in lowercase: `journal_mode=WAL` is refused, though `SQLx` would accept it. When an option is given twice, the last one counts, as in the framework. **`journal_mode` may only be `wal`** because every tenant file is made, opened and restored in WAL mode (below): a template asking for `delete`, `truncate`, `persist`, `memory` or `off` would disagree with every tenant file, and switching a file a pool has open out of WAL fails while other connections hold it. Any other option, or any other value, is refused (`UnsupportedTemplate`), so a typo can't slip through.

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

A tenant file is **made in write-ahead-logging (WAL) mode**, which SQLite keeps in the file, so every connection to it uses WAL, a tool's or the migrator's included, and a restored file is put back in WAL mode before anything opens it. Tenant connections open the file with write-ahead logging too, and **never in create mode**: a pool that reopens after the file is deleted fails rather than make a new, empty database.

## The path check

Before any file operation (create, open, check, delete) the package proves the path is a regular file inside the directory:

- the directory is canonicalised, and must still canonicalise to the same path each time, so a directory swapped for a symlink is refused;
- the file name is built from a validated key and a fixed suffix: one component, with no separator, `.` or `..`;
- an existing file must be a regular file, **not a symlink** (even one that points back inside), must have no other hard links, and must canonicalise to the expected path;
- a new file is created exclusively (`O_CREAT | O_EXCL`), which fails if anything is already at the path and never follows a symlink, so two concurrent creates can't both succeed;
- after connecting, `PRAGMA database_list` must report the expected canonical path for `main`;
- the first canonical form of `sqlite_directory` is kept for the life of the process: a symlink in the path repointed later is refused rather than followed.

Anything else is refused with `TenancyError::OutsideDirectory` or `SqliteDirectory`.

**The path is checked again after registration.** A registered tenant's path check runs again, with a comparison of the file's device and inode against the ones registered, every time a scope is entered, so a file swapped for a symlink, or deleted and created again, is never followed: the connection is forgotten and the tenant registered afresh. Every connection the pool opens also runs a statement that fails unless it opened the tenant's file, so a pool can't open a file swapped in between a check and its next connection.

## Dropping a tenant

`SqliteDatabaseManager::drop` deletes the `-wal`, `-shm` and `-journal` files, then the database file, then the migrator's lock files, checking each one first. `Tenants::deprovision` and `tenants:drop-database` close this process's pools for the tenant first.

On Unix, a connection that is already open keeps working on the deleted file until it closes. A request in flight during a drop can finish its queries, but what it writes goes nowhere: never to the central database or another tenant's. Later requests for the tenant fail with `TenantNotReady`.

## More than one process

Several processes (web servers, queue workers, `cargo run -- tenants:…` from a shell) can share one tenant directory. Each keeps its own pools and its own record of which tenants are ready. When one process drops a tenant's file, and perhaps a new tenant takes the key and gets a new file, the others' open connections still hold the deleted file. They don't keep serving it: at the next scope entry each process compares the file's device and inode with the ones it registered, sees a different file, forgets its connection and registers again, which fails with `TenantNotReady` until the new file is provisioned. Writes between the drop and that entry, by a scope already running, go to the deleted file.

Writers to one file take turns (see [Limits](#limits)); migrations of one tenant take turns through the lock file, across processes.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. SQLite rolls schema changes back with the transaction.

Runs against one tenant take turns through a `BEGIN IMMEDIATE` transaction on a lock table, in a lock file beside the tenant's file (`tenant_acme.sqlite-lock`). The lock can't live in the tenant's own file: SQLite allows one writer per file, so a transaction held there would block the migrations' own writes. The lock file is checked like the database file, and the operating system releases the lock if the process dies. A run waits for it at most [`migration_lock_timeout`](/reference/configuration) (30 seconds by default), then fails with `MigrationLockTimeout`, having migrated nothing. SQLite doesn't say which connection holds a lock, so the error names the lock file.

## Limits

- One writer per tenant file at a time. Writers wait up to five seconds (`SQLx`'s busy timeout), then fail.
- Database names are at most **128 characters**, leaving room for the suffixes in a 255-byte file name.
- The central-database protection compares file names without their extension and without regard to case, so a tenant file named like the central file is refused even in another directory: the safe side. It also compares device and inode, so the central file reached through a symlink with another name is recognised.
- With no server, nothing can count a database's open connections. The test of pool eviction checks that the write-ahead log is gone instead, which SQLite removes when the last connection closes.

## Single-database mode

Experimental, as on every driver. On SQLite, **no database-enforced isolation is planned**: the package scopes at the application level only. It protects code that goes through the package, and **can't stop a raw or unscoped query from reading or changing another tenant's rows**. The write guard reads SQLite's quoting (`"…"`, `` `…` ``, `[…]`), its parameters (`$name`, `:name`, `@name`) and its unnested comments. In single-database mode it refuses `UPDATE OR REPLACE`, `INSERT OR REPLACE` and `REPLACE` on tenant tables, which can delete another tenant's conflicting row. See [Single-database mode](/single-database).
