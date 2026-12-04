# How isolation works

This page explains, in plain terms, what keeps one tenant's work away from another's in database-per-tenant mode, and what happens when something goes wrong. The rest of the documentation says how to use each piece; this page says why they fit together.

## The idea: fail closed

Most tenancy bugs are not crashes. They are code that runs quietly with no tenant, or with the wrong one, and reads or writes data it shouldn't. The package is built so that those situations **become errors**. When it can't be sure which tenant a piece of work belongs to, it refuses to run it rather than guess. A failed request is a bug you can see and fix; a request that served another tenant's rows may never be noticed.

A tenant request passes five stages. Each one can refuse it, and each is a backstop for the ones before it.

<svg class="isolation-diagram" viewBox="0 0 720 540" role="img" aria-labelledby="isolation-title isolation-desc" xmlns="http://www.w3.org/2000/svg">
  <title id="isolation-title">The checks a tenant request passes through</title>
  <desc id="isolation-desc">Five stages from top to bottom: the boot checks, resolving the tenant, entering the tenant scope, the scope check in tenant helpers, and the check when each query executes, ending at the tenant's own database. Each stage has a refusal on the right.</desc>
  <defs>
    <marker id="iso-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" class="iso-arrowhead"/>
    </marker>
  </defs>

  <!-- Stage 1: boot -->
  <rect x="20" y="20" width="440" height="64" rx="8" class="iso-box"/>
  <text x="36" y="46" class="iso-title">1. The application boots</text>
  <text x="36" y="68" class="iso-text">The provider checks the configuration is safe</text>
  <line x1="460" y1="52" x2="488" y2="52" class="iso-refuse-line" marker-end="url(#iso-arrow)"/>
  <rect x="490" y="20" width="210" height="64" rx="8" class="iso-refuse"/>
  <text x="502" y="46" class="iso-refuse-title">Refuses to boot</text>
  <text x="502" y="68" class="iso-refuse-text">unpinned driver, shared cache</text>

  <line x1="240" y1="84" x2="240" y2="108" class="iso-flow" marker-end="url(#iso-arrow)"/>

  <!-- Stage 2: resolve -->
  <rect x="20" y="110" width="440" height="64" rx="8" class="iso-box"/>
  <text x="36" y="136" class="iso-title">2. A request arrives</text>
  <text x="36" y="158" class="iso-text">InitializeTenancy reads the key and finds the tenant</text>
  <line x1="460" y1="142" x2="488" y2="142" class="iso-refuse-line" marker-end="url(#iso-arrow)"/>
  <rect x="490" y="110" width="210" height="64" rx="8" class="iso-refuse"/>
  <text x="502" y="136" class="iso-refuse-title">404</text>
  <text x="502" y="158" class="iso-refuse-text">unknown tenant or bad key</text>

  <line x1="240" y1="174" x2="240" y2="198" class="iso-flow" marker-end="url(#iso-arrow)"/>

  <!-- Stage 3: scope -->
  <rect x="20" y="200" width="440" height="64" rx="8" class="iso-box"/>
  <text x="36" y="226" class="iso-title">3. tenancy::run enters the scope</text>
  <text x="36" y="248" class="iso-text">Key + tenant connection, now the default connection</text>
  <line x1="460" y1="232" x2="488" y2="232" class="iso-refuse-line" marker-end="url(#iso-arrow)"/>
  <rect x="490" y="200" width="210" height="64" rx="8" class="iso-refuse"/>
  <text x="502" y="226" class="iso-refuse-title">Not entered</text>
  <text x="502" y="248" class="iso-refuse-text">server reports another database</text>

  <line x1="240" y1="264" x2="240" y2="288" class="iso-flow" marker-end="url(#iso-arrow)"/>

  <!-- Stage 4: helper check -->
  <rect x="20" y="290" width="440" height="64" rx="8" class="iso-box"/>
  <text x="36" y="316" class="iso-title">4. Your code calls a tenant helper</text>
  <text x="36" y="338" class="iso-text">checked_key(): do the scope and the connection agree?</text>
  <line x1="460" y1="322" x2="488" y2="322" class="iso-refuse-line" marker-end="url(#iso-arrow)"/>
  <rect x="490" y="290" width="210" height="64" rx="8" class="iso-refuse"/>
  <text x="502" y="316" class="iso-refuse-title">Error</text>
  <text x="502" y="338" class="iso-refuse-text">no tenant, or a mismatch</text>

  <line x1="240" y1="354" x2="240" y2="378" class="iso-flow" marker-end="url(#iso-arrow)"/>

  <!-- Stage 5: query check -->
  <rect x="20" y="380" width="440" height="64" rx="8" class="iso-box"/>
  <text x="36" y="406" class="iso-title">5. Each query executes</text>
  <text x="36" y="428" class="iso-text">Is this connection's tenant the task's tenant?</text>
  <line x1="460" y1="412" x2="488" y2="412" class="iso-refuse-line" marker-end="url(#iso-arrow)"/>
  <rect x="490" y="380" width="210" height="64" rx="8" class="iso-refuse"/>
  <text x="502" y="406" class="iso-refuse-title">Query refused</text>
  <text x="502" y="428" class="iso-refuse-text">outside scope, central table rule</text>

  <line x1="240" y1="444" x2="240" y2="468" class="iso-flow" marker-end="url(#iso-arrow)"/>

  <!-- The tenant's database -->
  <rect x="120" y="470" width="240" height="48" rx="24" class="iso-db"/>
  <text x="240" y="499" text-anchor="middle" class="iso-title">tenant_acme</text>
</svg>

<style>
.isolation-diagram { width: 100%; height: auto; margin: 24px 0; font-family: var(--vp-font-family-base); }
.isolation-diagram .iso-box { fill: var(--vp-c-bg-soft); stroke: var(--vp-c-divider); stroke-width: 1.5; }
.isolation-diagram .iso-db { fill: var(--vp-c-brand-soft); stroke: var(--vp-c-brand-1); stroke-width: 1.5; }
.isolation-diagram .iso-refuse { fill: var(--vp-c-danger-soft); stroke: var(--vp-c-danger-2); stroke-width: 1.5; }
.isolation-diagram .iso-title { fill: var(--vp-c-text-1); font-size: 15px; font-weight: 600; }
.isolation-diagram .iso-text { fill: var(--vp-c-text-2); font-size: 13.5px; }
.isolation-diagram .iso-refuse-title { fill: var(--vp-c-danger-1); font-size: 14px; font-weight: 600; }
.isolation-diagram .iso-refuse-text { fill: var(--vp-c-text-2); font-size: 12px; }
.isolation-diagram .iso-flow { stroke: var(--vp-c-brand-1); stroke-width: 2; }
.isolation-diagram .iso-refuse-line { stroke: var(--vp-c-danger-2); stroke-width: 1.5; }
.isolation-diagram .iso-arrowhead { fill: var(--vp-c-text-2); }
</style>

## 1. The boot checks

Some mistakes would leak data on every request, so the package checks for them once, when the application starts, and **refuses to boot** until they're fixed. In database-per-tenant mode:

- **Every database-backed framework driver must be pinned to the central connection.** Inside a tenant scope the tenant's connection is the default, and any driver that uses "the default connection" would follow it. Without pinning, sessions and queued jobs would be written into tenant databases. The error lists every missing setting at once (`CentralConnectionsUnset`). See [Pinning central drivers](/database/pinning-central-drivers).
- **The default cache store must keep tenants apart** (`SharedDefaultCacheStore`). User IDs repeat across tenant databases, so framework features that cache by user ID, such as password resets, would otherwise share entries. See [Cache, locks and rate limits](/features/cache).
- **The database prefix must not be empty** (`EmptyDatabasePrefix`). The prefix is what stops a tenant key from naming an arbitrary database, including the central one.

## 2. Resolving the tenant

`InitializeTenancy` asks a resolver for a tenant key (from the subdomain, the domain, the path or a header), validates it as `[a-z0-9_-]{1,64}`, and asks your finder for the tenant. An unknown tenant, or a key that isn't valid, is a `404`: the request never runs as anyone. See [Resolvers and middleware](/features/resolvers-and-middleware).

## 3. The scope

`tenancy::run(&tenant, future)` runs `future` as the tenant. While it runs there is one **scope**, attached to the async task, that holds two things together:

- the tenant's **key**, and
- the tenant's **connection**, which is also made the task's default connection, so plain model queries go to the tenant's database.

The first time a tenant is entered, its connection is registered: a copy of the template connection with the database name set to the prefix plus the key (`tenant_acme`). Before it's used, the package connects once and checks that the server reports that database. If it doesn't, the scope isn't entered.

The scope belongs to the package, not to Laravel's shared request context, so two tenants run concurrently in one request can't overwrite each other. `tenancy::central` suspends it, and it ends when the future finishes, panics or is dropped.

## 4. The scope check in every tenant helper

The framework can reset the default connection without the package knowing, for example when it runs a job inline in a fresh context. Then the scope says "acme" while queries would go to the central database. A key without its connection is the dangerous half-state.

So every tenant-scoped helper (`for_tenant`, `require_key`, `current`, `TenantRef::load`, `TenantStore`, `TenantCache`, `JobTenant`) goes through one check, `tenancy::checked_key()`, which compares the scope with the active connection:

| Situation | Result |
|---|---|
| No tenant in scope | `NoTenant` |
| A tenant in scope, but the default connection isn't its connection | `ScopeConnectionMismatch` |
| A tenant's connection is active, but no tenant is in scope | `TenantConnectionWithoutTenant` |
| Scope and connection agree | The helper runs |

## 5. The check on every query

Helpers only cover code that calls them. As a final layer, the package hooks the framework's `before_executing`, which sees every builder and raw query just before it runs, with the connection it's about to use:

- **A query on a tenant's connection must run inside that tenant's scope.** A query awaited after its scope ended (an unwrapped streamed body, a `laravel::task::spawn` task) is refused with `TenantConnectionOutsideScope`. `for_tenant()` pins its query to the tenant's connection, so it can't drift to the central database either.
- **The central-connection rule** refuses a query on the central connection that names a tenant table: while a tenant scope is active by default, or always if you opt in. This catches code that lost its tenant connection and would otherwise read a same-named central table. See [Tenant tables and the central rule](/database/tenant-tables).

### Statements the package can't read

The guards read SQL with a small lexer. **A statement the lexer can't read reliably is refused, in every scope where the package reads SQL, reads included**, whatever tables it names. It can't tell what such a statement does, so it doesn't run it.

What counts as unreadable: a NUL byte anywhere; another control character (other than tab, line feed and carriage return) or DEL outside a string; a character outside ASCII outside quotes; PostgreSQL's `U&` strings and identifiers; braces (MySQL's ODBC escapes); a number run into a word (`0or`); on SQLite, a `'…'` string where an identifier belongs. Dynamic SQL is refused the same way inside a tenant scope, except on PostgreSQL tenant connections: a statement that starts with `DO`, or holds `PREPARE`, `EXECUTE` or `DEALLOCATE`, runs SQL from a string no reader sees. In single-database mode the write guard is stricter still in a tenant scope: it also refuses quoting that server settings read differently (PostgreSQL's `E'…'` and dollar quotes, MySQL's `"…"`, backslashes in strings and `/*! … */` comments). Each database page lists its dialect's forms.

| Where the package reads SQL | Refused with |
|---|---|
| Single-database mode, any statement inside a tenant scope | `UncheckedTenantWrite` |
| Database per tenant, the central connection, where the [central-connection rule](/database/tenant-tables#the-central-connection-rule) applies (inside a tenant scope by default) | `TenantTableOnCentral` |
| Database per tenant, a tenant connection | `OutsideTenantDatabase` |
| Single-database mode, inside a tenant scope: on PostgreSQL a server-wide statement, on MySQL `USE` or a database statement, on SQLite `ATTACH` or `DETACH` | `OutsideTenantDatabase` |

On a PostgreSQL tenant connection the server keeps reads and writes in the tenant's own database, so the package reads statements only for **server-wide statements**: on databases, roles, tablespaces and server settings, which the server doesn't bind to one database. It refuses them as text, not as a boundary: SQL a `DO` block or a function runs isn't seen, and `DO` isn't refused there, because tenant migrations use it. See [What a tenant connection's role can do](/database/postgresql#what-a-tenant-connection-s-role-can-do). With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant) (`tenant_database_users`, PostgreSQL 16 or later) the server refuses them itself, however they're sent, and this refusal stays as a second layer.

**What a user sees:** the query returns the error instead of running, and nothing reaches the database. In a request, unless the application handles the error, the response is `500`; in production the body is the framework's generic error page, and the message (for example ``refused a statement inside a tenant scope (tenant table `(none named)`): it has quoting, comments or characters the guard can't read reliably on this database``) goes to the log. In a job or command, the error is returned like any other query error. Rewrite the statement without the form, such as an ASCII alias for `café`, or run it from central code where that's appropriate.

### Server-wide statements on PostgreSQL {#server-wide-statements-on-postgresql}

The package reads every statement on a PostgreSQL tenant connection, and in [single-database mode](/single-database) every statement inside a tenant scope, and refuses with `OutsideTenantDatabase`:

- `CREATE`, `ALTER` or `DROP` of a `DATABASE`, `ROLE`, `USER`, `GROUP` or `TABLESPACE` (`CREATE USER MAPPING` too);
- `ALTER SYSTEM`, `REASSIGN OWNED` and `DROP OWNED`;
- `GRANT` and `REVOKE` of role membership, and of privileges `ON DATABASE` or `ON TABLESPACE`;
- a statement the package [can't read](#statements-the-package-can-t-read): a control character, a character outside ASCII outside quotes, a `U&` string or name. (In single-database mode the write guard also refuses these inside a tenant scope, with `UncheckedTenantWrite`.)

It finds them in any case, with comments or quoted names inside, in any statement of a call that sends several, and in prepared statements. `CREATE EXTENSION`, schemas, `DO` blocks, functions, and `GRANT` or `REVOKE` on tables, schemas and other objects inside the tenant's database aren't affected, so tenant migrations work as usual.

**This is a text filter, a backstop, not a boundary.** It doesn't see:

- **SQL built at run time**: a `DO` block, or a function a tenant creates, that runs `EXECUTE 'ALTER DATABASE …'`, or `EXECUTE 'ALTER ROLE CURRENT_USER PASSWORD …'`. The refusal catches only the plain statement. Checked on PostgreSQL 18: from a `DO` block, the role's own password changes, so every new connection with the old password fails (the central connection's too, when it uses the same role), and the attacker holds a working password for the shared role. `DO` isn't refused on PostgreSQL, because tenant migrations use it. From such SQL the role can still rename databases it owns and change their settings and privileges, and change its own defaults and its own password. PostgreSQL refuses `CREATE DATABASE` and `DROP DATABASE` inside a function, so creating or dropping a database still needs a plain statement, which is refused.
- **Functions that act on the server**: `pg_terminate_backend` and `pg_cancel_backend` end or cancel the role's other sessions, in any database.
- **`dblink` and `postgres_fdw`**, if a superuser installed one in a tenant database: they open connections of their own, which the package never sees. Only a superuser can install them.

The tests `known_limit_a_do_block_runs_server_statements_unseen` and `known_limit_functions_act_on_the_server_unseen` in `tests/postgres_server_statements.rs` record this. They're ignored by design, and pass when run. With [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant) the server refuses these statements itself, and the text refusal stays as a second layer.


## What "fails closed" costs you

The trade-off is that some ordinary-looking code errors instead of working, and you have to fix it the package's way:

- A streamed response body runs after the handler has returned. Wrap it in `tenancy::stream`.
- A spawned task doesn't inherit the scope. Start it with `tenancy::spawn`.
- An inline job runs in a fresh context. Give it `TenantAware`.

Each of these is explained under [Essentials](#essentials) below. Where the framework gives the package no way to check something (queued mail, job model fields, native SQLx queries), the documentation says so in a warning, and [Known limits](/project/known-limits) collects them.

## Essentials

::: warning Streamed response bodies run outside the tenant scope.
A `Streamed`, `JsonStream`, `EventStream` or `Download::stream` body is polled after the handler and every middleware have returned, so with no tenant and on the **central** connection. A plain model query inside it reads the central database and sends those rows to the tenant's client. **Wrap every streamed body that touches tenant data in `tenancy::stream(..)`** inside the handler. It re-enters the tenant and its connection on every poll:

```rust
Streamed::new(tenancy::stream(stream! { /* tenant queries */ }))
```

Rule B of the [central-connection rule](/database/tenant-tables#the-central-connection-rule) refuses such queries on declared tenant tables as a backstop.
:::

```rust
use laravel_rust_tenancy::{Tenant, tenancy};

#[derive(Clone)]
struct Team { slug: String }

impl Tenant for Team {
    fn tenant_key(&self) -> String { self.slug.clone() }
}

// Inside a request, job or command:
tenancy::run(&team, async {
    // Queries here use the tenant's database connection.
}).await?;
```

- **Hosts are compared in one form.** Every resolver and central-domain check goes through `resolvers::normalize_host`: lowercase, no port, no trailing dot. `example.com.` is the central domain `example.com`, and `acme.example.com.` is the tenant `acme`. `DomainResolver` passes that form to your lookup, so store custom domains the same way.
- **Tenant keys** must match `[a-z0-9_-]{1,64}`: lowercase only. An uppercase key such as `Acme` is rejected, never folded, so tenants can't meet on a case-insensitive database, collation or file system. The package builds connection names, database names, cache keys and SQL literals only from validated keys.
- **One scope, checked on every use.** A tenant scope records the tenant key, and in database-per-tenant mode the tenant's connection. Every tenant-scoped helper (`require_key`, `current`, `for_tenant`, `TenantRef::load`, `TenantStore`, `TenantCache`, `JobTenant`) goes through `tenancy::checked_key()`. That errors when the active default connection isn't the scope's (`ScopeConnectionMismatch`), or when a tenant connection is active with no tenant in scope (`TenantConnectionWithoutTenant`). Code that loses half of the scope fails instead of reading the wrong database. In database-per-tenant mode the check also runs **when each query executes**: a query on a tenant's connection outside that tenant's scope is refused with `TenantConnectionOutsideScope`, and `for_tenant()` pins its query to the tenant's connection. So a `for_tenant()` query awaited after its scope (in an unwrapped stream, say) fails instead of reading the central database.
- **Jobs run inline** (`dispatch_sync`, the `sync` queue connection, queued listeners, mail and notifications on `sync`) run in a fresh framework context, which resets the connection but not the package's scope. Tenant helpers there fail with `ScopeConnectionMismatch`. Give tenant jobs `TenantAware`, which re-enters the tenant properly.
- **Spawned tasks:** raw `tokio::spawn` **and** `laravel::task::spawn` do not carry the tenant. Use `tenancy::spawn`. A `laravel::task::spawn` task keeps the tenant's connection but not the scope, so its queries on that connection are refused.
- **The `tenant` context value is a log label only.** Laravel shares one context between every task of a request, so never read the tenant from `laravel::context::get("tenant")`. Use `tenancy::current_key()`, `tenancy::require_key()` or `tenancy::current::<T>()`. For logs and reported errors, the `tenant` [span](/features/logs-and-errors) carries the right key even while several tenants run at once.
