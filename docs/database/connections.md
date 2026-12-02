# Connections

`tenancy::run` registers the tenant's connection on first use, copied from the `tenant_template` connection with the database name set to `database_prefix` + key (default `tenant_acme`). The future runs with that connection as its default. `tenancy::central` switches back to the central connection.

Before a new tenant connection is registered, the package connects once and checks that the server reports the tenant's database (`verify_tenant_database`, on by default). A template URL with a `dbname` query parameter is refused, because it would override every tenant's database. `database_prefix` must not be empty in this mode (the app refuses to boot), and a tenant whose database would be the central or template connection's database is refused: by name (without regard to case on MySQL and SQLite), as the MySQL server stores it, and on SQLite by the file's device and inode.

A registered connection is checked again on an interval and after a failed query; see [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process).

## The template connection

Tenant connections are copies of the template, each with its tenant's database. The quick start makes the template a copy of the central connection:

```rust
.with_config(|config, _env| {
    let central = config.database.default.clone();             // the connection DATABASE_URL defines
    let template = config.database.connections[&central].clone();
    config.database.add_connection("tenant_template", template);  // tenant connections copy it
})
```

Change `TenancyConfig::template_connection` to use another name. See [Configuration](/reference/configuration).

## `connection_cache_size` bounds idle connections, not open connections

`TenancyConfig::connection_cache_size` (default 100) limits how many **idle** tenant connections stay registered. When the limit is exceeded, the least recently used idle connection is unregistered and its pools close once nothing uses them.

It does **not** limit the total number of open database connections:

- A tenant connection in use by a running scope is never evicted, so under load more than `connection_cache_size` tenant connections can be registered at once.
- Every registered tenant connection has its own pool of up to the template's `max_connections` physical connections.

The worst case is roughly (registered tenant connections) × `max_connections`, plus the central connection's pool. Size `max_connections` on the template, and PostgreSQL's `max_connections`, with that in mind.

## What the checks don't see

Every check the package makes on a query (the scope check, the [central-connection rule](/database/tenant-tables), the single-database write guard, and the MySQL and SQLite backstops) runs in the framework's query hook. **`AnyConnection::typed()` hands out the raw `SQLx` pool, which no hook sees.** A query run on it, or on a connection or transaction taken from it, isn't checked at all: on a tenant connection outside its scope, on the central connection with a tenant table, or across databases on MySQL and SQLite. The package itself uses `typed()` only for the migration lock. Treat code that calls it as you would raw SQL on a database with no tenancy.
