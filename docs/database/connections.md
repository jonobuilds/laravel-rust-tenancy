# Connections

## Introduction

In database-per-tenant mode, each tenant gets a database connection of its own. The first time `tenancy::run` runs work as `acme`, it registers a connection to `tenant_acme`, and the work runs with that connection as its default. `tenancy::central` switches back to the central connection.

You configure one connection, the template, and the package copies it for every tenant. This page covers setting up the template, sizing the pools, and the queries the package's checks don't see.

## Setting up the template connection {#the-template-connection}

```rust
.with_config(|config, _env| {
    let central = config.database.default.clone();             // the connection DATABASE_URL defines
    let template = config.database.connections[&central].clone();
    config.database.add_connection("tenant_template", template);  // tenant connections copy it
})
```

Tenant connections are copies of the template, each with its tenant's database: `database_prefix` plus the key, so `tenant_acme`. The quick start makes the template a copy of the central connection, as above. To use another name than `tenant_template`, change `TenancyConfig::template_connection`. See [Configuration](/reference/configuration).

A few things are refused, so a tenant can never land on the wrong database:

- **An empty `database_prefix`.** The application refuses to boot.
- **A template URL with a `dbname` query parameter**, which would override every tenant's database.
- **A tenant whose database would be the central or template connection's database.** See [Under the hood](#checking-a-new-connection).

Before a new tenant connection is registered, the package connects once and checks that the server reports the tenant's database. A registered connection is checked again on an interval and after a failed query: see [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process).

## Sizing the pools {#connection-cache-size-bounds-idle-connections-not-open-connections}

`TenancyConfig::connection_cache_size` (default 100) limits how many **idle** tenant connections stay registered. When the limit is exceeded, the least recently used idle connection is unregistered, and its pools close once nothing uses them.

It does **not** limit the total number of open database connections:

- A tenant connection in use by a running scope is never evicted, so under load more than `connection_cache_size` tenant connections can be registered at once.
- Every registered tenant connection has its own pool of up to the template's `max_connections` physical connections.

The worst case is roughly (registered tenant connections) × `max_connections`, plus the central connection's pool. Size `max_connections` on the template, and the database server's own `max_connections` (PostgreSQL's, say), with that in mind.

## What the checks don't see {#what-the-checks-don-t-see}

::: warning `AnyConnection::typed()` skips every check.
It hands out the raw `SQLx` pool, which no query hook sees, so a query on it can run on a tenant connection outside its scope, on the central connection against a tenant table, or across databases on MySQL and SQLite. Treat code that calls it as you would raw SQL on a database with no tenancy.
:::

Every check the package makes on a query (the scope check, the [central-connection rule](/database/tenant-tables), the single-database write guard, and the MySQL and SQLite backstops) runs in the framework's query hook. A query run on the raw pool, or on a connection or transaction taken from it, isn't checked at all. The package itself uses `typed()` only for the migration lock.

## Under the hood

### Checking a new connection {#checking-a-new-connection}

The check that the server reports the tenant's database is `verify_tenant_database`, on by default. A tenant whose database would be the central or template connection's database is refused by name (without regard to case on MySQL and SQLite), as the MySQL server stores it, and on SQLite by the file's device and inode.
