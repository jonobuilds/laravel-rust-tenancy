# Errors

## Introduction

Every error the package raises is a `TenancyError`, returned as a `laravel::Error` through `TenancyError::into_error()`, with the HTTP status the framework renders it with. This page lists every variant, its status, and when you'll see it, grouped by what you were doing.

Check for one with `error.is::<TenancyError>()`, and find which with `downcast_ref`:

```rust
use laravel_rust_tenancy::{TenancyError, TenantKey};

let error = TenancyError::NoTenant.into_error();
assert_eq!(error.status(), 500);
assert!(error.is::<TenancyError>());

let error = TenantKey::parse("../etc").unwrap_err();
assert!(matches!(
    error.downcast_ref::<TenancyError>(),
    Some(TenancyError::InvalidKey { .. })
));
```

Most errors are `500`: they mean the calling code or the configuration is wrong, not that the request was bad. The rest:

| Status | Errors | Why |
|---|---|---|
| `400` | `AmbiguousHost`, `AmbiguousTenantParameter`, `AmbiguousTenantCookie` | The request names its tenant more than one way |
| `403` | `InvalidSignature`, `SignedUrlTenantMismatch`, `SessionTenantMismatch`, `UserTenantMismatch`, `OriginHostMismatch`, `ImpersonationRefused` | A client could cause them on purpose |
| `404` | `TenantNotFound`, `InvalidKey`, `ReservedKey`, `WrongDomain`, `WrongTenant`, `TenantRowNotFound`, `SyncedResourceNotFound`, `NoSuchTenant` | A client could cause them on purpose. `WrongTenant` is a `404` so that a request can't learn that another tenant's row exists |
| `409` | `DatabaseExists`, `AlreadyProvisioned`, `IdentityConflict`, `DeletionInProgress`, `StaleLifecycleEvent` | Another operation got there first, for signup and onboarding routes to pass on |
| `422` | `DomainNotAllowed`, `DomainNotAttached`, `InvalidSetting`, `InvalidRedirectPath` | A value the application was given was refused, for forms to pass on |
| `503` | `TenantNotReady`, `TenantInMaintenance`, `TenantConnectionsBusy` | The tenant will be available again: once provisioned, once brought back up, or once another tenant's work finishes. `TenantNotReady`'s status is `TenancyConfig::not_ready_status` |

## Identifying the tenant {#identifying-the-tenant}

| Variant | Status | When |
|---|---|---|
| `TenantNotFound` | 404 | No tenant matches the request, and the application responds `404` to unknown tenants. |
| `InvalidKey` | 404 | A tenant key isn't 1 to 64 lowercase ASCII letters, digits, `_` or `-`. |
| `ReservedKey` | 404 | A tenant key is in `TenancyConfig::reserved_keys`, such as `www`, so it never names a tenant. |
| `WrongDomain` | 404 | The route is for tenants and the request came to a central domain, or the route is central and the request came to another host. |
| `NoCentralDomains` | 500 | A central-only route was reached, but no central domains are configured, so the package can't tell central requests apart. |
| `AmbiguousHost` | 400 | The request's host can't be read unambiguously: it has two `Host` headers, or, with `HostSource::ForwardedHost`, more than one `X-Forwarded-Host` value, or, with `InitializeTenancyFromOrigin`, more than one `Origin` header. See [Behind a proxy](/features/custom-domains#behind-a-proxy). |
| `AmbiguousTenantParameter` | 400 | `QueryResolver` found its query parameter more than once in the request's URL, so no tenant is chosen. See [`QueryResolver`](/features/resolvers-and-middleware#queryresolver). |
| `AmbiguousTenantCookie` | 400 | `CookieResolver` found its cookie more than once in the request, so no tenant is chosen. See [`CookieResolver`](/features/resolvers-and-middleware#cookieresolver). |
| `OriginHostMismatch` | 403 | `InitializeTenancyFromOrigin` found the request's `Origin` and `Host` naming different tenants, and the group didn't call `allow_host_tenant_mismatch()`. See [Identify by Origin](/features/identify-by-origin#when-origin-and-host-disagree). |
| `TenantNotReady` | 503 | The tenant's row exists but its database isn't ready: it doesn't exist, provisioning hasn't finished, or a deprovision has started dropping it. The status is `TenancyConfig::not_ready_status`. See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants). |
| `TenantInMaintenance` | 503 | The tenant was taken down with `tenants:down`. Distinct from `TenantNotReady`: the tenant is provisioned, and an operator took it down on purpose. Carries `retry_after`, the seconds clients should wait if the operator said. See [Maintenance mode](/features/maintenance). |
| `FinderReturnedOtherTenant` | 500 | A tenant finder asked for one key returned a tenant with another, such as a lookup that matched by a case- or accent-insensitive collation. Refused, so a key never runs as another tenant. |
| `NotEnumerable` | 500 | The application's finder doesn't implement `TenantFinder::chunk`, so tenants can't be enumerated. |
| `ChunkOutOfOrder` | 500 | A finder's chunk wasn't in ascending key order after its cursor. |

## Sessions and signed-in users {#sessions-and-users}

| Variant | Status | When |
|---|---|---|
| `SessionTenantMismatch` | 403 | The session belongs to another tenant, or to the central application. The session was invalidated. See `BindSessionToTenant`. |
| `NoTenancyDecision` | 500 | `BindSessionToTenant` ran before any tenant or central decision, so it couldn't tell which tenant the session belongs to. Put `InitializeTenancy` or `EnsureCentral` before it. |
| `SessionStartedAfterBinding` | 500 | `BindSessionToTenant` ran before `StartSession`, so the session was never bound to a tenant. The request ran as a guest's. Put `StartSession` first. |
| `SessionStartedBeforeTenancy` | 500 | With `sessions_in_tenant_database`, the session was read before the tenant was known, so from another database than the tenant's. Put `InitializeTenancy` at the start of the `web` group. |
| `TenantSessions` | 500 | At boot: `sessions_in_tenant_database` is on with settings it can't work with. The error says which. See [Keeping sessions in the tenant's database](/features/sessions#sessions-in-the-tenant-database). |
| `UserTenantMismatch` | 403 | The signed-in user doesn't belong to the current tenant. The user was logged out and the session invalidated. See `EnsureUserBelongsToTenant`. |

## Running code as a tenant {#running-code-as-a-tenant}

These mean tenant code ran without its tenant, or with the wrong one. See [When tenant code is refused](/features/running-commands#the-scope-check).

| Variant | Status | When |
|---|---|---|
| `NoTenant` | 500 | Tenant-scoped work ran with no current tenant. This is a bug in the calling code rather than a bad request, so it renders as `500`. |
| `WrongTenantType` | 500 | The current tenant isn't of the type that `tenancy::current` asked for. |
| `TenantConnectionOutsideScope` | 500 | A query ran on a tenant's connection outside that tenant's scope, such as a `for_tenant()` builder awaited after its scope ended, or a task that kept the connection but lost the scope. Run it inside `tenancy::run`, or wrap streams with `tenancy::stream` and tasks with `tenancy::spawn`. |
| `TenantConnectionWithoutTenant` | 500 | No tenant key is in scope, but the default connection reaches a tenant's database, as in a task from `laravel::task::spawn` inside a tenant scope. Spawn with `tenancy::spawn`. |
| `ScopeConnectionMismatch` | 500 | Tenant-scoped code ran inside a tenant scope, but the default connection isn't the tenant's, as when the framework runs a job inline in a fresh context. See [Inline jobs](/features/running-commands#inline-jobs). |
| `TenantTableOnCentral` | 500 | In database-per-tenant mode, a query on the central connection named a tenant table, or couldn't be read, where the central-connection rule applies. See `CentralTableRule` and [the central-connection rule](/database/tenant-tables#the-central-connection-rule). |
| `UnscopedQuery` | 500 | With [`refuse_unscoped_queries`](/database/tenant-tables#refusing-unscoped-queries), a query ran neither as a tenant nor inside `tenancy::central`. Run it in one of them; give the framework's `migrate` and `db:seed` `--database` with the central connection's name. |
| `UnscopedConnection` | 500 | At boot: `unscoped_connection` isn't the application's default connection, is the central or the template connection, or the application is in single-database mode. The error says which. Set it with `TenancyConfig::refuse_unscoped_queries`. |
| `UncheckedTenantWrite` | 500 | In single-database mode, inside a tenant scope, a write to a tenant table the package can't recognise as tenant-checked was refused, or a statement it can't read at all, reads included. The error names the first tenant table the statement names, or `(none named)`. See [Statements the package can't read](/guide/how-isolation-works#statements-the-package-can-t-read). |
| `OutsideTenantDatabase` | 500 | On a MySQL or SQLite tenant connection, a statement that names, or may name, another database was refused. On PostgreSQL, a server-wide statement (on a database, role, tablespace or the server's settings) on a tenant connection. In single-database mode inside a tenant scope, the same statements a tenant connection refuses for reaching or managing other databases: a server-wide statement (PostgreSQL), `USE` or a database statement (MySQL), or `ATTACH` or `DETACH` (SQLite). A backstop, not a boundary: see [MySQL](/database/mysql#isolation-between-tenants), [SQLite](/database/sqlite#isolation-between-tenants) and [PostgreSQL](/database/postgresql#what-a-tenant-connection-s-role-can-do). |
| `WrongTenant` | 404 | A model row belongs to another tenant, or a write would move it to another tenant. Renders as `404`, so a request can't learn that another tenant's row exists. |
| `TenantRowNotFound` | 404 | The current tenant has no row with the key a `TenantRef` holds. |
| `TenantsFailed` | 500 | `TenantResults::into_result`: work run for several tenants failed for the tenants it names, in key order. Each failure was logged with its tenant. See [Scheduled tasks for tenants](/features/running-commands#scheduled-tasks-for-tenants). |

## Configuration and boot {#configuration-and-boot}

Most of these stop the application booting, so you see them before any request.

| Variant | Status | When |
|---|---|---|
| `NotConfigured` | 500 | The application didn't add `TenancyServiceProvider`. |
| `RequiresDatabaseMode` | 500 | A per-tenant database command or operation ran outside database-per-tenant mode. The error names the command and the mode. See [Console commands](/reference/console-commands#what-the-commands-need). |
| `CentralConnectionsUnset` | 500 | In database-per-tenant mode, database-backed framework drivers have no explicit connection, so they would follow the tenant connection inside tenant scopes. The error lists each missing setting with how to set it. See [Pinning central drivers](/database/pinning-central-drivers). |
| `SharedDefaultCacheStore` | 500 | In either mode, the default cache store doesn't keep tenants' keys apart, so tenants would share login throttling (a success on one resets another's count), isolated commands' locks and password resets. Make the default a `tenancy-memory`, `tenancy-database` or `tenancy-redis` store, list your own tenant-scoped driver in `tenant_cache_drivers`, or set `allow_shared_default_cache`. See [Cache, locks and rate limits](/features/cache). |
| `UnboundStatefulApi` | 500 | Laravel's `stateful_api()` is on, and the `api` routes it names don't have `BindSessionToTenant`, so a session of one tenant would be accepted on another. The application refuses to boot, in either mode. Add the middleware after `InitializeTenancy` or `EnsureCentral`. See [API routes that use the session](/features/authentication#stateful-api). |
| `EmptyCachePrefix` | 500 | A `tenancy-redis` cache store was configured without a key prefix, so `flush` couldn't tell its keys from others in the same Redis database. |
| `InvalidDatabasePrefix` | 500 | The configured database prefix isn't ASCII letters, digits and `_`. |
| `EmptyDatabasePrefix` | 500 | In database-per-tenant mode, `database_prefix` is empty, so tenant keys would name databases directly, and the database manager would have no prefix to restrict it. |
| `MixedDrivers` | 500 | In database-per-tenant mode, the central and template connections use different drivers. The application refuses to boot. |
| `DriverNotEnabled` | 500 | A connection uses a driver this build of the package wasn't compiled for. Enable its feature. |
| `UnsupportedDriver` | 500 | A connection uses a driver the package doesn't support, such as MariaDB. |
| `UnsupportedTemplate` | 500 | The template connection can't be copied for a tenant. The error says why. |
| `RowLevelSecurity` | 500 | [Row-level security](/database/row-level-security) can't work as configured, or a migration asked for what it can't do. No tenant is entered until it can. The error says what's missing. |
| `SqliteDirectory` | 500 | SQLite tenants need `TenancyConfig::sqlite_directory`, and it isn't set, isn't absolute, or isn't a directory. |
| `CentralDatabaseUnknown` | 500 | On MySQL, the central connection names no database, so the package won't create, migrate or drop a tenant database. Name the database in the central connection's URL. |
| `WorkflowStoreNotTenantAware` | 500 | The default workflow store isn't a `tenancy` store wrapping the framework's `database` or `memory` store, so every tenant would share one set of wait tokens and unique keys. Refused in both modes. The provider wraps the default itself, so this means the application's config set `config.workflow.default` afterwards: add `laravel_rust_tenancy::workflows::configure(config);` after that line, as the message says. See [Workflows](/features/workflows#setting-up-the-store). |

## Tenant databases and connections {#tenant-databases}

| Variant | Status | When |
|---|---|---|
| `DatabaseNameTooLong` | 500 | A tenant database name would be longer than the tenant driver allows: 63 bytes on PostgreSQL, 64 on MySQL, 128 on SQLite. |
| `TenantDatabaseName` | 500 | The name a tenant gives its database (`Tenant::database_name`) can't be used: it doesn't start with `database_prefix`, holds other characters than a key may, or the tenant doesn't store its database identity. See [Choosing the database's name](/database/creating-and-removing-tenants#database-name). |
| `TenantSchema` | 500 | The tenant asks for a schema and can't have one. The error says why. See [Schema per tenant](/database/tenant-schemas#giving-a-tenant-a-schema). |
| `TenantConnectionsBusy` | 503 | `max_open_tenants` tenants are in use in this process, and none finished within `open_tenants_wait`. Nothing was connected. See [Limiting open tenants](/database/connections#max-open-tenants). |
| `InvalidDatabaseName` | 500 | A database name contains characters outside ASCII letters, digits, `_` and `-`. |
| `OutsidePrefix` | 500 | A database manager refused to create or drop a database outside its prefix. |
| `ConnectionNameTaken` | 500 | A tenant's connection name is already a configured connection, such as the central one. |
| `ConnectionNameConflict` | 500 | Two tenants' `connection_name()` is the same name, which is already registered for the other tenant. |
| `DatabaseMismatch` | 500 | A new tenant connection reached a different database than the tenant's. See `verify_tenant_database` in [Configuration](/reference/configuration#checks). |
| `TenantIsCentral` | 500 | A tenant's database is the central connection's database. |
| `ProtectedDatabase` | 500 | A tenant operation would have dropped or provisioned the central or template connection's database. |
| `WrongDriver` | 500 | An operation for one driver was given a connection to another. |
| `NotPostgres` | 500 | A PostgreSQL-only operation was given a connection to another database. |
| `OutsideDirectory` | 500 | An SQLite tenant file doesn't resolve to a regular file inside the configured directory, such as a symlink, a hard link, or a path that leaves it. See [SQLite](/database/sqlite#the-path-check). |
| `TestDatabaseExists` | 500 | `testing::with_tenant_database` found the test tenant's database already there, such as one left by an interrupted run. It refuses to reuse it: drop it with `tenants:drop-database --orphan`, or use another key. |

## Provisioning, migrations and database identity {#provisioning}

| Variant | Status | When |
|---|---|---|
| `DatabaseExists` | 409 | `Tenants::provision` found the new tenant's database already there (an earlier tenant's, or a concurrent call's). It's left alone: a new tenant never adopts an existing database. |
| `AlreadyProvisioned` | 409 | `Tenants::resume_provisioning` found the database already marked ready, and wasn't given `IfReady::Migrate`. |
| `IdentityConflict` | 409 | The finder's compare-and-set `store_database_identity` found the row no longer held the identity the run loaded: another provisioning run, a pending-pool claim, deprovisioning or `tenants:record-identity` changed it first. Also raised when a row, loaded again after a write, doesn't hold what was written (changed since, or a finder that didn't store it). The run leaves nothing of its own behind: a database it created is dropped again, a pending one it claimed is dropped or returned to the pool, and a deprovision drops nothing. Load the tenant again and retry: a retry continues the database the other run created, when its marker carries the identity now stored. See [Handling a provisioning race](/database/database-identity#when-another-run-got-there-first). |
| `DatabaseIdentityMismatch` | 500 | The tenant's database exists but doesn't carry the identity stored for the tenant, or none is stored and a database exists under the tenant's name: it belongs to someone else, typically an earlier tenant with the key. Refused by requests, provisioning and the console, never served or migrated. With none stored (`recorded: false`, as for a tenant whose database was made before identities were recorded), the message says so and names `tenants:record-identity --tenant=KEY`. If the database isn't the tenant's, check its data, then drop it by hand as the server's admin account. See [Database identity](/database/database-identity). |
| `DatabaseIdentityRequired` | 500 | `require_database_identity` is on and the tenant doesn't store its database's identity. It isn't served or provisioned. See [Requiring an identity](/database/database-identity#requiring-an-identity). |
| `DatabaseNotOwned` | 500 | A destructive or data-reading operation (`Tenants::deprovision`, scheduled deletion, `tenants:drop-database`, `tenants:restore`, `tenants:backup`, `tenants:usage`) found a database under the tenant's name, on the server the tenant names, that it can't prove is the tenant's: its marker doesn't carry the identity stored for the tenant, it has no marker, or it's a pending database. Nothing was dropped, cleared or read. Typically the tenant's row was changed to name another server, where a database of the same name belongs to someone else. The error names the operation, the stored identity and what the marker says. Check the database by hand. See [Removing a tenant](/database/creating-and-removing-tenants#removing-a-tenant). |
| `PartiallyApplied` | 500 | A tenant migration failed on MySQL after some of its schema changes, so it's partially applied. Later runs refuse to pass it until it's repaired by hand and its row in `tenant_migrations` is deleted. See [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes). |
| `MigrationLockTimeout` | 500 | Tenant migrations waited `migration_lock_timeout` for the tenant's migration lock and didn't get it, on any driver: another migration of the tenant is still running, or another session holds the lock. `blocking` names the session holding it (on SQLite, which doesn't say, the lock file). Nothing was migrated; run it again. |
| `StaleLifecycleEvent` | 409 | `lifecycle::as_tenant` was given a `TenantProvisioned` event whose database identity is no longer the tenant's: the tenant was deprovisioned, and perhaps provisioned again under the same key, after the event was dispatched. The listener's work isn't run, so it never reaches the new database. See [Lifecycle events](/features/lifecycle-events#listeners-run-centrally). |

## Per-tenant database accounts {#per-tenant-database-accounts}

| Variant | Status | When |
|---|---|---|
| `MySqlTenantUsers` | 500 | With [a MySQL user per tenant](/database/mysql#a-mysql-user-per-tenant): the settings can't hold (at boot: the deprecated `mysql_tenant_users` without MySQL, `tenant_database_users` on SQLite or in single-database mode, or `sql_backstop` off without a user per tenant on MySQL); a tenant has no stored user, or its stored password can't be decrypted (tenant connections are refused, never made as the template's user); the central `tenant_database_user_locks` table is missing (run `migrate`; until then tenants are refused and nothing is provisioned or deprovisioned); another process held the tenant's lock past `migration_lock_timeout`; `--rotate` met a stored password the server rejects (use `--rotate --repair`), or couldn't check it; or an account statement failed. |
| `PostgresTenantRoles` | 500 | With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant): the server is older than PostgreSQL 16, or the template connection's role lacks `CREATEDB` or `CREATEROLE`, or `tenant_temporary_tables` is set, which isn't available (at boot, on every driver); a tenant has no stored role, or its stored password can't be read (tenant connections are refused, never made as the admin account); the central `tenant_database_user_locks` table is missing (run `migrate`; until then tenants are refused); another process held the tenant's roles lock past `migration_lock_timeout` (the error names its session); a tenant database isn't owned by the admin account; an object in it belongs to another role; a `SECURITY DEFINER` routine in it has an unpinned `search_path`; `--rotate` met a stored password the server rejects (use `--rotate --repair`), or couldn't check it; a tenant's role is missing; or a role statement failed. |

## Pending databases and database servers {#pending-databases-and-servers}

| Variant | Status | When |
|---|---|---|
| `PendingDatabases` | 500 | [Pending databases](/database/pending-databases) can't work as configured or as asked: outside database-per-tenant mode, with a pending prefix that clashes with `database_prefix` or the central or template database, with the pool off for `tenants:pending-create COUNT`, a tenant migration that needs a tenant or queries another connection while a pending database is built, on MySQL one that makes a view, trigger, routine or event, or `Tenants::provision_from_pending` for a tenant that already has a database identity. The message says which. |
| `DatabaseServers` | 500 | [Database servers](/database/database-servers) can't work as configured or as asked: outside database-per-tenant mode, with SQLite tenants, a server of another driver than the template's, a name or host that isn't valid, a server already registered, one that can't hold a role per tenant without `--insecure-shared-admin-account`, a server still in use, a registry table that hasn't been migrated, or a tenant that names another server than the one its database or account is on (moving a tenant isn't supported). The message says which. |
| `ServerNotApproved` | 500 | A tenant names a database server the registry doesn't hold. The tenant isn't served or provisioned anywhere. Register the server with `tenants:server-add`, or correct the tenant's row. |
| `ServerFingerprintMismatch` | 500 | A registered server reports a fingerprint that isn't accepted for it, or one equal to the central or template connection's server's. Checked when its connections are set up and on the revalidation interval. After a failover or major upgrade you made on purpose, `tenants:server-trust NAME` accepts it. See [Trusting a server again](/database/database-servers#fingerprints). |

## Features {#features}

| Variant | Status | When |
|---|---|---|
| `InvalidSignature` | 403 | A request to a route behind `ValidateTenantSignature` had an invalid or expired signature. See [Signed URLs](/features/signed-urls). |
| `SignedUrlTenantMismatch` | 403 | A tenant-signed URL was used for another tenant, or carried no tenant. |
| `SignedUrlParameterReserved` | 500 | A route parameter passed to a tenant-signed URL helper was named `_tenant`. |
| `SignedUrlTenantIgnored` | 500 | `_tenant` is in the application's `signed_url_ignore`, so clients could change it. |
| `TenantUrlUnavailable` | 500 | `urls` can't build the tenant's host: its primary domain is empty, a central domain, another tenant's subdomain or not a host name; the host would be a central domain however it was built (a key that is a central domain's first label); the scheme isn't `http` or `https`; or no tenant URL domain can be worked out. See [When there's no URL to build](/features/tenant-urls#when-there-s-no-url-to-build). |
| `TenantUrlNotSignable` | 500 | `urls::signed_route` was asked for a URL the framework builds on another host: outside a request on the tenant's host, only a route in a domain group can be signed for the tenant. See [Signing a tenant's URLs](/features/tenant-urls#signed). |
| `InvalidRedirectPath` | 422 | An impersonation's redirect path, or a path given to `urls::to`, isn't a path on the tenant's own host: it must start with one `/`, and carry no scheme, host, backslash or control character. See [Building a tenant's URLs](/features/tenant-urls#building-a-tenant-s-urls). |
| `OutsideTenantStorage` | 500 | A tenant storage path would leave the tenant's directory: empty, absolute, with an empty, `.` or `..` segment, a backslash or a control character. See [Tenant storage](/features/storage#what-s-refused). |
| `TenantStorageMismatch` | 500 | A `TenantDisk` was used in another tenant's scope, or outside the scope it was made in; or a file was copied or moved to another tenant's disk. |
| `TenantDiskNeedsLookup` | 500 | A disk in `tenant_disks` was opened with `storage::disk`, `storage::default_disk` or `TenantDisk::for_tenant`, which can't look up the tenant's own. Use `storage::open` or `TenantDisk::open`. See [Giving a tenant a disk of its own](/features/storage#own-disk) |
| `TenantFlush` | 500 | A tenant tried to flush a `TenantStore`, which would remove every tenant's entries. Flush from central code. |
| `LockOwnerInAnotherTenant` | 500 | A lock was taken under an owner that already holds a lock of the same name in another tenant (one `Lock` reused across tenants, or `restore_lock` with another tenant's owner), or centrally while a tenant holds it. Unique jobs never raise it. Take a new lock for each tenant. See [When you see `LockOwnerInAnotherTenant`](/features/cache#when-you-see-lockownerinanothertenant). |
| `WorkflowWithoutScope` | 500 | A workflow was started, resumed, found, listed, cancelled or retried with no scope at all: neither a tenant scope nor `tenancy::central`. The tenant-aware store never treats a missing scope as central. Wrap central code in `tenancy::central` (a route behind `EnsureCentral` already is), keep tenant code in its scope, and start and resume after `db::transaction`. The framework's `workflow:*` commands are exempt. See [Central workflows](/features/workflows#central-workflows). |
| `WorkflowScopeLost` | 500 | As `WorkflowWithoutScope`, when the context's `tenant` log label suggests a tenant scope ended under the work: inside `db::transaction`, in a task spawned without `tenancy::spawn`, or in a step of a tenant's run not wrapped in `as_tenant`. See [Workflows](/features/workflows#starting-and-resuming-inside-a-transaction). |
| `ReservedWorkflowAttribute` | 500 | A workflow start or `run.set_attribute` used the attribute name `tenancy.segment` or `tenant`, in any letter case. Both are the tenant-aware store's. See [Attributes](/features/workflows#attributes). |
| `WorkflowAttributeTooLong` | 500 | A workflow attribute's name or value is longer than the 255 characters the framework's attributes table holds. Refused before anything is written. See [Attributes](/features/workflows#attributes). |
| `CentralWorkflowLinkInTenant` | 500 | `workflows::central_resume_url` or `central_webhook_url` was called inside a tenant scope. See [Central workflows](/features/workflows#central-workflows). |
| `UnsegmentedResumeFromTenant` | 500 | `workflows::resume_unsegmented` was called inside a tenant scope. Runs from before the tenant-aware store belong to no tenant, so only central code resumes them. See [Workflows](/features/workflows#runs-started-before-the-upgrade). |
| `ImpersonationRefused` | 403 | An impersonation token was refused: unknown, tampered with, expired, already used, for another tenant, guard or database, consumed on a central domain, or its user isn't the tenant's. The reason is logged, not shown. See [Impersonation](/features/impersonation#what-consume-refuses). |
| `ImpersonationInTenantScope` | 500 | `Impersonation::create` was called inside a tenant scope. Tokens are created by central code only. It catches mistakes: code that calls `tenancy::central` first isn't refused. See [Impersonation](/features/impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code). |
| `InvalidSetting` | 422 | A [tenant setting](/features/settings)'s name or value was refused: an empty or overlong name, a control character, a value longer than 60,000 bytes as JSON, a stored value read as the wrong type, or an application name or mail sender that isn't safe for a header. |
| `DomainNotAllowed` | 422 | `TenantDomain::attach` was given a host that can't belong to the tenant: an empty host; one with anything but ASCII letters, digits, `.` and `-` (attach internationalised domains in punycode, `xn--…`); a central domain; another tenant's subdomain of a central domain or of the tenant URL domain (`globex.example.com` for tenant `acme`); or a host that is still another tenant's primary domain. See [Custom domains](/features/custom-domains#storing-domains-with-the-built-in-tenant-model). |
| `DomainNotAttached` | 422 | `TenantDomain::make_primary` was given a domain that isn't attached to the tenant. Attach it first. |
| `SyncInTenantScope` | 500 | A `syncing` function was called inside a tenant scope. They run from central code only. See [Syncing central rows into tenants](/features/resource-syncing). |
| `SyncedResourceNotFound` | 404 | `syncing::attach` was given a global id with no central row. Nothing was recorded. |
| `NoSuchTenant` | 404 | The tenant directory doesn't know the tenant, for `syncing::attach` or `deletion::schedule`, or for a recorded copy `push` or `tenants:sync` tried to write. `syncing::forget_tenant` removes the records of a tenant you removed yourself. |
| `DeletionInTenantScope` | 500 | A `deletion` function was called inside a tenant scope. Deletions are scheduled, cancelled and carried out from central code only. See [Scheduled deletion](/features/scheduled-deletion). |
| `DeletionInProgress` | 409 | `tenants:delete-due` or `tenants:delete` has claimed the tenant's deletion, so it can't be cancelled or rescheduled. A claim that doesn't finish is tried again after 15 minutes. See [Scheduled deletion](/features/scheduled-deletion#what-tenants-delete-due-does). |
