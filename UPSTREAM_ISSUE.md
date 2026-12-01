# Draft upstream issue: not posted

Target: https://github.com/laravel/rust-framework (the `repository` in `laravel-rust` 0.1.2's `Cargo.toml`)

---

**Title:** Export `Migrator` so packages can run their own migration set on a named connection

**Version:** `laravel-rust` 0.1.2

### What I'm trying to do

I'm building a multi-tenancy package with a database for each tenant. Tenant databases have their own schema, separate from the application's central migrations. The package needs to run **a separate set of migrations** (built with `laravel::db::migrations!`) against **a connection it registered at runtime** with `db::manager().add_connection(..)`, and to report that set's status.

### What stops it today

- `Migrator` (`laravel-rust-database/src/db/migrations.rs:170`) has public fields and public `migrate`, `ran` and `has_run` methods. However, `laravel::db` only re-exports the database crate with `pub(crate) use laravel_database::db::*` (`laravel-rust/src/db/mod.rs:41`), and `Migrator` isn't in the public list.
- `Migrations` is public, but its only public operation is `add`. `Migration`'s fields are private, and `by_name` is `#[doc(hidden)]`, so a package can't run the migrations itself.
- `Registrar::migrations()` merges package migrations into the application's single set. That suits central tables but not per-tenant schemas.
- `migrate --database=CONNECTION` runs the application's set on another connection, not a separate one. Commands also can't be invoked from another command through public API.

As a result, the package has to ship its own migrator, duplicating the framework's transaction and bookkeeping logic.

### Proposal

Either of these would be enough:

1. Re-export `Migrator` and `Ran` from `laravel::db`, keeping the current public fields and methods.
2. Or add a method that keeps the type private, for example:

   ```rust
   impl Migrations {
       /// Run this set's pending migrations on `connection`, recording them in `table`.
       pub async fn migrate_on(&self, connection: &AnyConnection, table: &str, starting: impl FnMut(&str)) -> Result<usize>;
       /// The migrations of this set recorded in `table` on `connection`.
       pub async fn ran_on(&self, connection: &AnyConnection, table: &str) -> Result<Vec<Ran>>;
   }
   ```

A configurable bookkeeping table name (defaulting to `migrations`) would let a separate set live beside the central one on a shared database. That matters for tenancy packages in single-database mode.

### Nice to have

- A hook for taking a lock around a run, or documentation saying callers should hold their own (for example a Postgres advisory lock), so that concurrent deploys don't race.

Happy to send a PR for either option.
