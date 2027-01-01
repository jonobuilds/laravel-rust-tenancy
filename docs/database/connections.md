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

## Short-lived passwords {#short-lived-passwords}

A password provider on the template connection, such as one that fetches Amazon RDS IAM tokens, is kept on every tenant connection that logs in as the template's user, and asked for a password with that user. A tenant connection that logs in as the tenant's own user or role ([a MySQL user per tenant](/database/mysql#a-mysql-user-per-tenant), [a PostgreSQL role per tenant](/database/postgresql)) drops it and uses the tenant's stored password, so the provider never sees another user. In single-database mode tenants use the central connection, and its provider.

## Sizing the pools {#connection-cache-size-bounds-idle-connections-not-open-connections}

`TenancyConfig::connection_cache_size` (default 100) limits how many **idle** tenant connections stay registered. When the limit is exceeded, the least recently used idle connection is unregistered, and its pools close once nothing uses them.

It does **not** limit the total number of open database connections:

- A tenant connection in use by a running scope is never evicted, so under load more than `connection_cache_size` tenant connections can be registered at once.
- Every registered tenant connection has its own pool of up to the template's `max_connections` physical connections.

The worst case is roughly (registered tenant connections) × `max_connections`, plus the central connection's pool. Size `max_connections` on the template, and the database server's own `max_connections` (PostgreSQL's, say), with that in mind.

### Limiting open tenants {#max-open-tenants}

To cap the connections a process opens, set `max_open_tenants`:

```rust
tenancy.max_open_tenants = std::num::NonZeroUsize::new(20);
```

The process then keeps the pools of at most 20 tenants open, in use or idle. A tenant that isn't connected takes the place of the one idle longest. When all 20 are in use, it waits up to `open_tenants_wait` (5 seconds by default), then fails with `TenantConnectionsBusy` (`503`).

The most connections a process holds is then this limit times the template's `max_connections`, plus the central pool's. A tenant entered inside another tenant's scope needs a place of its own, so a limit of `1` refuses nested scopes.

## When a connection is lost {#lost-connections}

If the connection drops while a query runs, Laravel reconnects and sends the query once more. That includes writes, but not cursors or anything in a transaction. When the server had committed the write and only its reply was lost, the write happens twice.

The package's own writes allow for it: provisioning, migrations, removal, pending databases, identities, roles and accounts, cache locks and one-time tokens finish as if the reply had arrived, or fail and can be run again.

**Your own tenant writes** need the care the framework's upgrade guide asks for: give a row that must not exist twice a unique index, or write it in a transaction, which is never sent again. In single-database mode, put the tenant column in that index.

## What the checks don't see {#what-the-checks-don-t-see}

::: warning A connection from another database manager skips every check.
Every check the package makes on a query (the scope check, the [central-connection rule](/database/tenant-tables), the single-database write guard, and the MySQL and SQLite backstops) is a `before_executing` hook on the application's database manager. A connection from a `DatabaseManager` you make yourself (`DatabaseManager::new(..).connect(..)`), or from another database client crate, isn't checked at all: a query on it can run outside a tenant's scope, on the central database against a tenant table, or across databases on MySQL and SQLite. Treat code that does so as you would raw SQL on a database with no tenancy.
:::

Since Laravel Rust 0.3 there's no raw driver pool to reach past the hooks: every query on a connection from `laravel::db`, a transaction's included, runs them. The package's own sessions for role passwords, account statements and locks come from a manager of its own, so no hook of the application's, or listener, sees what they send (see [PostgreSQL](/database/postgresql#passwords)); the guards don't need to, since those statements are the package's.

## Under the hood

### Losing a reply {#losing-a-reply}

What each of the package's operations does when a write commits and its reply is lost:

| Operation | What happens |
|---|---|
| Provisioning, migrating, making and claiming a pending database | Finish. Each write carries the run's own random identity, so finding it already there means this run wrote it |
| `CREATE DATABASE` for a tenant tracked with a stored identity | Finishes. The identity was written first, so no other run can have made the database |
| `CREATE DATABASE` for a tenant without one | Refused as `DatabaseExists`, since nothing says who made it. The new database is left, empty and without a marker, for `resume_provisioning` to carry on with, which `tenants:create-database` and the `ProvisionTenant` job call |
| `DROP DATABASE` | Sent under [the drop lock](/database/creating-and-removing-tenants#the-drop-lock), and never sent again, since another process may have made the tenant's database anew. If the database is gone, it finishes. If one is there, it fails: run it again. `tenants:migrate-fresh` and `tenants:restore` can be run again too |
| Removing a tenant | Finishes, except as above, and when the lost reply is of clearing the stored identity: that's an `IdentityConflict`, with nothing dropped. Run it again |
| The migration lock | Waited for again, for what's left of `migration_lock_timeout`, never for longer. Losing the reply to its release doesn't fail the run: closing the connection releases it |
| Role statements on PostgreSQL | Run in a transaction, so they aren't repeated. A role made by a commit whose reply was lost is found and kept |
| Rotating a tenant's PostgreSQL role | Finishes if the new password was stored. If it wasn't, the previous role stays the tenant's, and the command fails |
| Discarding a pending database | If it isn't dropped, its row stays, and [`tenants:pending-clear --stale=MINUTES`](/database/pending-databases#checking-and-clearing) drops both |
| Rotating a tenant's MySQL password | Never repeated. The rotation fails and restores the password it had, trying twice, so the tenant still logs in. If another process has rotated it since, the account gets the password that one stored |
| Making a tenant's MySQL trigger again with its own account | Starts again from locking the table, so the trigger is never dropped without the lock. A row written in between is [refused](/database/mysql#how-definers-are-changed), and never misses the trigger |
| Impersonation and login handoff tokens | The token is spent and the login fails. Issue another |
| Claiming a scheduled deletion | That tenant is skipped until the claim times out, and the next run finishes it |

`tests/lost_lifecycle.rs` and `tests/lost_replies.rs` run each through a proxy that loses the reply of every statement in turn, on PostgreSQL and MySQL. `tests/review10_lifecycle.rs` has another process at work in between. SQLite has no connection to lose.


### Checking a new connection {#checking-a-new-connection}

The check that the server reports the tenant's database is `verify_tenant_database`, on by default. A tenant whose database would be the central or template connection's database is refused by name (without regard to case on MySQL and SQLite), as the MySQL server stores it, and on SQLite by the file's device and inode.
