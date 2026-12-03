# PostgreSQL

PostgreSQL is the default driver: the `postgres` feature is on unless you turn default features off.

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.5", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.5"
```

## Tenant databases

- Each tenant is a database on the template connection's server, named `database_prefix` + key: `tenant_acme`. Names are at most **63 bytes**, PostgreSQL's identifier limit, checked before any SQL is built.
- `PostgresDatabaseManager` runs `CREATE DATABASE` and `DROP DATABASE … WITH (FORCE)` on the central connection, so its role needs `CREATEDB`. `WITH (FORCE)` ends other sessions on the database being dropped, but only those the central role may signal: another role's session (an autovacuum worker, a monitoring tool) fails the drop with "permission denied to terminate process". The manager then tries again, five times over about 1.5 seconds, and returns the error if the session is still there. MySQL waits for other sessions instead, and SQLite removes the file regardless, so they don't need this.
- The template is a `postgres://` URL or typed `PgConnectOptions`. A URL with a `dbname` parameter is refused: `SQLx` applies it after the path, so every tenant would reach the template's database.
- A new tenant connection is checked once, with `SELECT current_database()`, then its [provisioning marker](/database/creating-and-removing-tenants#not-ready-tenants) is read.

## Migrations

Each tenant migration runs in a transaction with its row in `tenant_migrations`. PostgreSQL rolls schema changes back with the transaction, so a migration that fails leaves nothing behind, and the next run retries it.

Runs against one tenant take turns through a session-level **advisory lock** (`pg_advisory_lock`), held on a connection taken out of the pool. Advisory locks belong to a database, so each tenant has its own.

## The query guards

The guards read statements as PostgreSQL does: nested `/* */` comments, `"…"` identifiers, and dollar-quoted (`$$ … $$`) and escape (`E'…'`) strings. In single-database mode, a write to a tenant table that holds a dollar-quoted or escape string is refused, because the guard can't read past it reliably.

## Single-database mode

Experimental, as on every driver. PostgreSQL is the one driver where **row-level security is planned for 0.2**, giving database-enforced isolation. Until then the package scopes at the application level only. See [Single-database mode](/single-database).
