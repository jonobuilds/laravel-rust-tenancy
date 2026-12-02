# SQLite

Enable the `sqlite` feature, and the framework's SQLite driver:

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-sqlite"] }
laravel-rust-tenancy = { version = "0.1.0-beta.3", default-features = false, features = ["sqlite"] }
```

## Tenant databases are files

Each tenant is one file, `{database_prefix}{key}.sqlite`, in **`TenancyConfig::sqlite_directory`**. It must be an absolute path to an existing directory, and the application refuses to boot without one.

The template connection decides the driver and the pool settings. Its own file isn't used for tenants. It must be an `sqlite:` URL to a file. These are refused, at boot and again when a tenant is entered:

- in-memory databases (`sqlite::memory:`, `mode=memory`), which can't hold a tenant;
- `mode=ro` and `immutable`;
- a custom VFS (`vfs=…`), which could put every tenant in one place;
- typed `SqliteConnectOptions`, which the package can't inspect for any of these.

`laravel-rust` 0.1.4 parses SQLite URLs with `SQLx` 0.9, which accepts only `mode`, `cache`, `immutable` and `vfs`, so nothing else can change where a connection goes.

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

Tenant connections open the file with write-ahead logging, and **never in create mode**: a pool that reopens after the file is deleted fails rather than make a new, empty database.

## The path check

Before any file operation (create, open, check, delete) the package proves the path is a regular file inside the directory:

- the directory is canonicalised, and must still canonicalise to the same path each time, so a directory swapped for a symlink is refused;
- the file name is built from a validated key and a fixed suffix: one component, with no separator, `.` or `..`;
- an existing file must be a regular file, **not a symlink** (even one that points back inside), must have no other hard links, and must canonicalise to the expected path;
- a new file is created exclusively (`O_CREAT | O_EXCL`), which fails if anything is already at the path and never follows a symlink, so two concurrent creates can't both succeed;
- after connecting, `PRAGMA database_list` must report the expected canonical path for `main`.

Anything else is refused with `TenancyError::OutsideDirectory`.

## Dropping a tenant

`SqliteDatabaseManager::drop` deletes the `-wal`, `-shm` and `-journal` files, then the database file, then the migrator's lock files, checking each one first. `Tenants::deprovision` and `tenants:drop-database` close this process's pools for the tenant first.

On Unix, a connection that is already open keeps working on the deleted file until it closes. A request in flight during a drop can finish its queries, but what it writes goes nowhere: never to the central database or another tenant's. Later requests for the tenant fail with `TenantNotReady`.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. SQLite rolls schema changes back with the transaction.

Runs against one tenant take turns through a `BEGIN IMMEDIATE` transaction on a lock table, in a lock file beside the tenant's file (`tenant_acme.sqlite-lock`). The lock can't live in the tenant's own file: SQLite allows one writer per file, so a transaction held there would block the migrations' own writes. The lock file is checked like the database file, and the operating system releases the lock if the process dies.

## Limits

- One writer per tenant file at a time. Writers wait up to five seconds (`SQLx`'s busy timeout), then fail.
- Database names are at most **128 characters**, leaving room for the suffixes in a 255-byte file name.
- The central-database protection compares file names without their extension, so a tenant file named like the central file is refused even in another directory: the safe side.
- With no server, nothing can count a database's open connections. The test of pool eviction checks that the write-ahead log is gone instead, which SQLite removes when the last connection closes.

## Single-database mode

Experimental, as on every driver. On SQLite, **no database-enforced isolation is planned**: the package scopes at the application level only. It protects code that goes through the package, and **can't stop a raw or unscoped query from reading or changing another tenant's rows**. The write guard reads SQLite's quoting (`"…"`, `` `…` ``, `[…]`), its parameters (`$name`, `:name`, `@name`) and its unnested comments. In single-database mode it refuses `UPDATE OR REPLACE`, `INSERT OR REPLACE` and `REPLACE` on tenant tables, which can delete another tenant's conflicting row. See [Single-database mode](/single-database).
