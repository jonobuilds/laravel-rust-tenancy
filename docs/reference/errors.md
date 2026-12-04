# Errors

Every error the package raises is a `TenancyError`, returned as a `laravel::Error` with the status below through `TenancyError::into_error()`. Check for one with `error.is::<TenancyError>()`.

Most are `500`: they mean the calling code or the configuration is wrong, not that the request was bad. Errors that a client could cause on purpose are `403` or `404`, and `WrongTenant` is a `404` so that a request can't learn that another tenant's row exists. `TenantNotReady` is a `503`, as the tenant will be available once provisioned. `DatabaseExists`, `AlreadyProvisioned` and `IdentityConflict` are `409`, and `DomainNotAllowed` and `DomainNotAttached` are `422`, for signup and onboarding routes to pass on.

```rust
let error = TenancyError::NoTenant.into_error();

assert_eq!(error.status(), 500);
assert!(error.is::<TenancyError>());
```

| Variant | Status | When |
|---|---|---|
| `NoTenant` | 500 | Tenant-scoped work ran with no current tenant. This is a bug in the calling code rather than a bad request, so it renders as `500`. |
| `InvalidKey` | 404 | A tenant key isn't 1 to 64 lowercase ASCII letters, digits, `_` or `-`. |
| `ReservedKey` | 404 | A tenant key is in `TenancyConfig::reserved_keys`, such as `www`, so it never names a tenant. |
| `TenantNotFound` | 404 | No tenant matches the request, and the application responds `404` to unknown tenants. |
| `WrongDomain` | 404 | The route is for tenants and the request came to a central domain, or the route is central and the request came to another host. |
| `NoCentralDomains` | 500 | A central-only route was reached, but no central domains are configured, so the package can't tell central requests apart. |
| `NotConfigured` | 500 | The application didn't add `TenancyServiceProvider`. |
| `WrongTenantType` | 500 | The current tenant isn't of the type that `tenancy::current` asked for. |
| `CentralConnectionsUnset` | 500 | In database-per-tenant mode, database-backed framework drivers have no explicit connection, so they would follow the tenant connection inside tenant scopes. |
| `TenantConnectionOutsideScope` | 500 | A query ran on a tenant's connection outside that tenant's scope, such as a `for_tenant()` builder awaited after its scope ended, or a task that kept the connection but lost the scope. |
| `TestDatabaseExists` | 500 | `testing::with_tenant_database` found the test tenant's database already there, such as one left by an interrupted run. It refuses to reuse it. |
| `RequiresDatabaseMode` | 500 | A per-tenant database command ran outside database-per-tenant mode. |
| `InvalidSignature` | 403 | A request to a route behind `ValidateTenantSignature` had an invalid or expired signature. |
| `SignedUrlTenantMismatch` | 403 | A tenant-signed URL was used for another tenant, or carried no tenant. |
| `SignedUrlParameterReserved` | 500 | A route parameter passed to a tenant-signed URL helper was named `_tenant`. |
| `SignedUrlTenantIgnored` | 500 | `_tenant` is in the application's `signed_url_ignore`, so clients could change it. |
| `SharedDefaultCacheStore` | 500 | In database-per-tenant mode, the default cache store doesn't keep tenants' keys apart. |
| `EmptyCachePrefix` | 500 | A `tenancy-redis` cache store was configured without a key prefix, so `flush` couldn't tell its keys from others in the same Redis database. |
| `InvalidDatabasePrefix` | 500 | The configured database prefix isn't ASCII letters, digits and `_`. |
| `DatabaseNameTooLong` | 500 | A tenant database name would be longer than the tenant driver allows: 63 bytes on PostgreSQL, 64 on MySQL, 128 on SQLite. |
| `OutsidePrefix` | 500 | A database manager refused to touch a database outside its prefix. |
| `InvalidDatabaseName` | 500 | A database name contains characters outside ASCII letters, digits, `_` and `-`. |
| `UnsupportedTemplate` | 500 | The template connection can't be copied for a tenant. |
| `ConnectionNameTaken` | 500 | A tenant's connection name is already a configured connection, such as the central one. |
| `NotEnumerable` | 500 | The application's finder doesn't implement `TenantFinder::chunk`, so tenants can't be enumerated. |
| `ChunkOutOfOrder` | 500 | A finder's chunk wasn't in ascending key order after its cursor. |
| `AmbiguousHost` | 400 | The request's host can't be read unambiguously: it has two `Host` headers, or, with `HostSource::ForwardedHost`, more than one `X-Forwarded-Host` value, or, with `InitializeTenancyFromOrigin`, more than one `Origin` header. See [Behind a proxy](/features/custom-domains#behind-a-proxy). |
| `TenantsFailed` | 500 | `TenantResults::into_result`: work run for several tenants failed for the tenants it names. Each failure was logged with its tenant. See [Scheduled tasks for tenants](/features/running-commands#scheduled-tasks-for-tenants). |
| `AmbiguousTenantParameter` | 400 | `QueryResolver` found its query parameter more than once in the request's URL, so no tenant is chosen. See [`QueryResolver`](/features/resolvers-and-middleware#queryresolver). |
| `OriginHostMismatch` | 403 | `InitializeTenancyFromOrigin` found the request's `Origin` and `Host` naming different tenants, and the group didn't call `allow_host_tenant_mismatch()`. See [Identify by Origin](/features/identify-by-origin). |
| `WrongTenant` | 404 | A model row belongs to another tenant, or a write would move it to another tenant. Renders as `404`, so a request can't learn that another tenant's row exists. |
| `TenantRowNotFound` | 404 | The current tenant has no row with the key a `TenantRef` holds. |
| `SessionTenantMismatch` | 403 | The session belongs to another tenant, or to the central application. The session was invalidated. See `BindSessionToTenant`. |
| `DatabaseMismatch` | 500 | A new tenant connection reached a different database than the tenant's. |
| `EmptyDatabasePrefix` | 500 | In database-per-tenant mode, `database_prefix` is empty, so tenant keys would name databases directly, and the database manager would have no prefix to restrict it. |
| `TenantIsCentral` | 500 | A tenant's database is the central connection's database. |
| `ConnectionNameConflict` | 500 | Two tenants' `connection_name()` is the same name, which is already registered for the other tenant. |
| `UserTenantMismatch` | 403 | The signed-in user doesn't belong to the current tenant. The user was logged out and the session invalidated. See `EnsureUserBelongsToTenant`. |
| `TenantFlush` | 500 | A tenant tried to flush a `TenantStore`, which would remove every tenant's entries. |
| `UncheckedTenantWrite` | 500 | In single-database mode, inside a tenant scope, a write to a tenant table the package can't recognise as tenant-checked was refused, or a statement it can't read at all, reads included. See [Statements the package can't read](/guide/how-isolation-works#statements-the-package-can-t-read). |
| `TenantConnectionWithoutTenant` | 500 | No tenant key is in scope, but the default connection reaches a tenant's database, as in a task from `laravel::task::spawn` inside a tenant scope. |
| `ScopeConnectionMismatch` | 500 | Tenant-scoped code ran inside a tenant scope, but the default connection isn't the tenant's, as when the framework runs a job inline in a fresh context. |
| `TenantTableOnCentral` | 500 | In database-per-tenant mode, a query on the central connection named a tenant table, or couldn't be read, where the central-connection rule applies. See `CentralTableRule`. |
| `NoTenancyDecision` | 500 | `BindSessionToTenant` ran before any tenant or central decision, so it couldn't tell which tenant the session belongs to. Put `InitializeTenancy` or `EnsureCentral` before it. |
| `TenantNotReady` | 503 | The tenant's row exists but its database isn't ready: it doesn't exist, provisioning hasn't finished, or a deprovision has started dropping it. The status is `TenancyConfig::not_ready_status`. See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants). |
| `ProtectedDatabase` | 500 | A tenant operation would have dropped or provisioned the central or template connection's database. |
| `WrongDriver` | 500 | An operation for one driver was given a connection to another. |
| `MixedDrivers` | 500 | In database-per-tenant mode, the central and template connections use different drivers. The application refuses to boot. |
| `DriverNotEnabled` | 500 | A connection uses a driver this build of the package wasn't compiled for. Enable its feature. |
| `UnsupportedDriver` | 500 | A connection uses a driver the package doesn't support, such as MariaDB. |
| `SqliteDirectory` | 500 | SQLite tenants need `TenancyConfig::sqlite_directory`, and it isn't set, isn't absolute, or isn't a directory. |
| `OutsideDirectory` | 500 | An SQLite tenant file doesn't resolve to a regular file inside the configured directory, such as a symlink, a hard link, or a path that leaves it. See [SQLite](/database/sqlite#the-path-check). |
| `PartiallyApplied` | 500 | A tenant migration failed on MySQL after some of its schema changes, so it's partially applied. Later runs refuse to pass it until it's repaired. See [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes). |
| `NotPostgres` | 500 | A PostgreSQL-only operation was given a connection to another database. |
| `DatabaseExists` | 409 | `Tenants::provision` found the new tenant's database already there (an earlier tenant's, or a concurrent call's). It's left alone: a new tenant never adopts an existing database. |
| `IdentityConflict` | 409 | The finder's compare-and-set `store_database_identity` found the row no longer held the identity the run loaded: another provisioning run, a pending-pool claim, deprovisioning or `tenants:record-identity` changed it first. Also raised when a row, loaded again after a write, doesn't hold what was written (changed since, or a finder that didn't store it). The run leaves nothing of its own behind: a database it created is dropped again, a pending one it claimed is dropped or returned to the pool, and a deprovision drops nothing. Load the tenant again and retry. |
| `PendingDatabases` | 500 | [Pending databases](/database/pending-databases) can't work as configured or as asked: on MySQL, outside database-per-tenant mode, with a pending prefix that clashes with `database_prefix` or the central or template database, with the pool off for `tenants:pending-create COUNT`, a tenant migration that needs a tenant or queries another connection while a pending database is built, or `Tenants::provision_from_pending` for a tenant that already has a database identity. The message says which. |
| `DatabaseServers` | 500 | [Database servers](/database/database-servers) can't work as configured or as asked: outside database-per-tenant mode, with SQLite tenants, a server of another driver than the template's, a name or host that isn't valid, a server already registered, one that can't hold a role per tenant without `--insecure-shared-admin-account`, a registry table that hasn't been migrated, or a tenant that names another server than the one its database or account is on (moving a tenant isn't supported). The message says which. |
| `ServerNotApproved` | 500 | A tenant names a database server the registry doesn't hold. The tenant isn't served or provisioned. |
| `ServerFingerprintMismatch` | 500 | A registered server reports a fingerprint that isn't accepted for it, or one equal to the central or template connection's server's. After a failover or major upgrade you made on purpose, `tenants:server-trust NAME` accepts it. See [Fingerprints](/database/database-servers#fingerprints). |
| `AlreadyProvisioned` | 409 | `Tenants::resume_provisioning` found the database already marked ready, and wasn't given `IfReady::Migrate`. |
| `TenantUrlUnavailable` | 500 | `urls` can't work out the tenant's host: its primary domain is empty, central or not a host name. See [Tenant URLs](/features/tenant-urls). |
| `TenantUrlNotSignable` | 500 | `urls::signed_route` was asked for a URL the framework builds on another host. See [Signed](/features/tenant-urls#signed). |
| `TenantInMaintenance` | 503 | The tenant was taken down with `tenants:down`. Distinct from `TenantNotReady`; carries `retry_after`. See [Maintenance mode](/features/maintenance). |
| `OutsideTenantStorage` | 500 | A tenant storage path would leave the tenant's directory. See [Tenant storage](/features/storage#what-s-refused). |
| `TenantStorageMismatch` | 500 | A `TenantDisk` was used in another tenant's scope, or outside the scope it was made in. |
| `ImpersonationRefused` | 403 | An impersonation token was refused: unknown, tampered with, expired, already used, for another tenant, guard or database, consumed on a central domain, or its user isn't the tenant's. The reason is logged, not shown. See [Impersonation](/features/impersonation#what-consume-refuses). |
| `ImpersonationInTenantScope` | 500 | `Impersonation::create` was called inside a tenant scope. Tokens are created by central code only. It catches mistakes: code that calls `tenancy::central` first isn't refused. See [Impersonation](/features/impersonation#the-tenant-scope-refusal-catches-mistakes-not-deliberate-code). |
| `SyncInTenantScope` | 500 | A `syncing` function was called inside a tenant scope. They run from central code only. See [Syncing central rows into tenants](/features/resource-syncing). |
| `DeletionInTenantScope` | 500 | A `deletion` function was called inside a tenant scope. Deletions are scheduled, cancelled and carried out from central code only. See [Scheduled deletion](/features/scheduled-deletion). |
| `DeletionInProgress` | 409 | `tenants:delete-due` has claimed the tenant's deletion, so it can't be cancelled or rescheduled. A claim that doesn't finish is tried again after 15 minutes. See [Scheduled deletion](/features/scheduled-deletion#what-tenants-delete-due-does). |
| `FinderReturnedOtherTenant` | 500 | A tenant finder asked for one key returned a tenant with another, such as a lookup that matched by a case- or accent-insensitive collation. Refused, so a key never runs as another tenant. |
| `InvalidSetting` | 422 | A [tenant setting](/features/settings)'s name or value was refused: an empty or overlong name, a control character, a value longer than 60,000 bytes as JSON, a stored value read as the wrong type, or an application name or mail sender that isn't safe for a header. |
| `InvalidRedirectPath` | 422 | An impersonation's redirect path isn't a relative path on the tenant's host. |
| `DatabaseIdentityMismatch` | 500 | The tenant's database exists but doesn't carry the identity stored for the tenant, or none is stored and a database exists under the tenant's name: it belongs to someone else, typically an earlier tenant with the key. Refused by requests, provisioning and the console. With none stored (`recorded: false`, as after upgrading to beta.4), the message says so and names `tenants:record-identity --tenant=KEY`. See [Database identity](/database/database-identity). |
| `DomainNotAllowed` | 422 | `TenantDomain::attach` was given an empty host or a central domain. |
| `DomainNotAttached` | 422 | `TenantDomain::make_primary` was given a domain that isn't attached to the tenant. |
| `SyncedResourceNotFound` | 404 | `syncing::attach` was given a global id with no central row. Nothing was recorded. |
| `NoSuchTenant` | 404 | The tenant directory doesn't know the tenant, for `syncing::attach` or `deletion::schedule`, or for a recorded copy `push` or `tenants:sync` tried to write. `syncing::forget_tenant` removes a deleted tenant's records. |
| `MigrationLockTimeout` | 500 | Tenant migrations waited `migration_lock_timeout` for the tenant's migration lock and didn't get it, on any driver. `blocking` names the session holding it (on SQLite, which doesn't say, the lock file). Nothing was migrated. |
| `CentralDatabaseUnknown` | 500 | On MySQL, the central connection names no database, so the package won't create, migrate or drop a tenant database. |
| `OutsideTenantDatabase` | 500 | On a MySQL or SQLite tenant connection, a statement that names, or may name, another database was refused. On PostgreSQL, a server-wide statement (on a database, role, tablespace or the server's settings) on a tenant connection. In single-database mode inside a tenant scope, the same statements a tenant connection refuses for reaching or managing other databases. A backstop, not a boundary: see [MySQL](/database/mysql#isolation-between-tenants), [SQLite](/database/sqlite#isolation-between-tenants) and [PostgreSQL](/database/postgresql#what-a-tenant-connection-s-role-can-do). |
| `MySqlTenantUsers` | 500 | With [a MySQL user per tenant](/database/mysql#a-mysql-user-per-tenant): the settings can't hold (at boot); a tenant has no stored user, or its stored password can't be decrypted (tenant connections are refused, never made as the template's user); the central `tenant_database_user_locks` table is missing (run `migrate`; until then tenants are refused and nothing is provisioned or deprovisioned); another process held the tenant's lock past `migration_lock_timeout`; `--rotate` met a stored password the server rejects (use `--rotate --repair`), or couldn't check it; or an account statement failed. |
| `PostgresTenantRoles` | 500 | With [a PostgreSQL role per tenant](/database/postgresql#a-postgresql-role-per-tenant): the server is older than PostgreSQL 16, or the template connection's role lacks `CREATEDB` or `CREATEROLE`, or `tenant_temporary_tables` is set, which this release withdrew (at boot, on every driver); a tenant has no stored role, or its stored password can't be read (tenant connections are refused, never made as the admin account); the central `tenant_database_user_locks` table is missing (run `migrate`; until then tenants are refused); another process held the tenant's roles lock past `migration_lock_timeout` (the error names its session); a tenant database isn't owned by the admin account; an object in it belongs to another role; a `SECURITY DEFINER` routine in it has an unpinned `search_path`; `--rotate` met a stored password the server rejects (use `--rotate --repair`), or couldn't check it; a tenant's role is missing; or a role statement failed. |
