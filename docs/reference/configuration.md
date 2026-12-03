# Configuration

The package's settings are the `TenancyConfig` section. `TenancyServiceProvider` sets the defaults. Change them in the application's config, which runs after the provider's:

```rust
let app = Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.mode = Mode::Database;
        tenancy.central_domains = vec!["example.com".into()];
    })
    .create();
```

The package reads no environment variables. Tenancy settings (mode, central connection, prefix, rules) are deployment structure, set in `src/app.rs`, not per-environment secrets.

## `TenancyConfig`

| Field | Default | What it does |
|---|---|---|
| `mode` | `Mode::Database` | How tenants are isolated: `Mode::Database` (each tenant has its own database, reached through its own connection) or `Mode::SingleDatabase` (tenants share one database, and rows carry a tenant column). See [Single-database mode](/single-database) |
| `central_domains` | empty | Hosts that serve the central application rather than a tenant, such as `example.com` |
| `central_connection` | `None` | The connection that holds central data, such as the tenants table, sessions and jobs. `None` uses the application's default connection |
| `template_connection` | `"tenant_template"` | In database-per-tenant mode, the connection that tenant connections copy, with the database name swapped. See [Connections](/database/connections) |
| `database_prefix` | `"tenant_"` | In database-per-tenant mode, the prefix of every tenant database's name: tenant `acme` uses database `tenant_acme`. The database managers' `from_config` refuse to create or drop any database whose name doesn't start with it. Must not be empty in this mode |
| `verify_tenant_database` | `true` | In database-per-tenant mode, whether a tenant's connection is checked to reach the tenant's database: the package connects and fails with `DatabaseMismatch` unless the server reports the tenant's database (on SQLite, its file's canonical path). Independent of `check_tenant_readiness`. Turn it off only in tests that register connections without a server; it also turns off the [maintenance](/features/maintenance) check, which reads the same marker |
| `check_tenant_readiness` | `true` | In database-per-tenant mode, whether a tenant's connection is registered for a request only when its database exists and its marker says ready (otherwise `TenantNotReady`), and checked again on `readiness_revalidate_interval`. See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants). Turn it off only in tests that register connections without a server; it also turns off the [maintenance](/features/maintenance) check, which reads the same marker |
| `check_tenant_maintenance_per_request` | `false` | Read a tenant's [maintenance](/features/maintenance) state on every request and job, with one query on its connection. Off, each process reads it with the marker at registration and every `readiness_revalidate_interval`, so `tenants:down` reaches other processes within that interval |
| `readiness_revalidate_interval` | 30 seconds | How long a registered tenant connection is trusted before the next scope entry checks its database again (still ready, same identity); a failed query on it also makes the next entry check. See [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process) |
| `migration_lock_timeout` | 30 seconds | How long tenant migrations wait for the tenant's migration lock, on every driver, before failing with `MigrationLockTimeout`, which names the session holding it. See [PostgreSQL](/database/postgresql#migrations), [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes) and [SQLite](/database/sqlite#migrations). With per-tenant database users, also how long changing a tenant's account waits for another process changing it |
| `tenant_database_users` | `false` | In database-per-tenant mode, give each tenant its own database account and connect tenants as it: on PostgreSQL 16 or later [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant), on MySQL [a user per tenant](/database/mysql#a-mysql-user-per-tenant). Needs `mysql_users::migrations()`. Refused on SQLite and in single-database mode |
| `pending_pool_size` | `0` | In database-per-tenant mode on PostgreSQL or SQLite, how many [pending databases](/database/pending-databases) `tenants:pending-create --fill` keeps made and migrated ahead of time, for `Tenants::provision_from_pending`. `0` turns the pool off. Above `0`, the application refuses to boot on MySQL, in single-database mode, or with a pending prefix that clashes |
| `pending_database_prefix` | `"pending_"` | The prefix of pending databases' names, followed by 24 random lowercase letters and digits. Must not be empty, and neither it nor `database_prefix` may start with the other (compared without case), so no tenant key names a pending database. The central and template connections' databases must not start with it |
| `mysql_tenant_users` | `false` | The same switch as `tenant_database_users`, under its name before 0.1.0-beta.7. Refused on a driver other than MySQL |
| `mysql_tenant_user_host` | `"%"` | The host part of tenants' MySQL accounts |
| `mysql_tenant_user_prefix` | `"tnt_"` | The start of tenants' account names, followed by 12 random letters and digits: 1 to 20 lowercase letters, digits or `_` on MySQL, 1 to 18 on PostgreSQL |
| `sql_backstop` | `true` | On MySQL with a user per tenant, `false` turns off the package's SQL backstop. Refused otherwise. See [MySQL](/database/mysql#the-sql-backstop) |
| `host_source` | `HostSource::Host` | Where resolvers and central-domain checks read the host: `HostSource::Host` reads the `Host` header and ignores `X-Forwarded-Host` even from a trusted proxy; `HostSource::ForwardedHost` follows a trusted proxy's `X-Forwarded-Host` and refuses a request with more than one value (`AmbiguousHost`, `400`). See [Behind a proxy](/features/custom-domains#behind-a-proxy) |
| `reserved_keys` | `www`, `api`, `admin`, `app`, `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs`, `central` | Keys that are never tenants. `TenantKey::parse` refuses them with `ReservedKey` (`404`), so they never resolve, can't be entered and can't be provisioned. See [Reserved keys](/database/creating-and-removing-tenants#reserved-keys) |
| `sqlite_directory` | `None` | In database-per-tenant mode on SQLite, the absolute path of the directory that holds tenant databases: tenant `acme` is `tenant_acme.sqlite` in it. The application refuses to boot without a usable one. See [SQLite](/database/sqlite) |
| `tenant_tables` | empty | Tables that exist only in tenant databases, in addition to the tables of models declared with `tenant_model!` or `belongs_to_tenant!`. List tables reached only through raw SQL here |
| `shared_tables` | empty | Tenant tables whose name also exists in the central database on purpose, such as `users`. `CentralTableRule::Always` doesn't refuse them on the central connection. `CentralTableRule::WhileInTenantScope` ignores this list |
| `central_table_rule` | `CentralTableRule::WhileInTenantScope` | In database-per-tenant mode, when a query on the central connection that names a tenant table is refused. See [the central-connection rule](/database/tenant-tables#the-central-connection-rule) |
| `tenant_column` | `"tenant_id"` | In single-database mode, the column that holds the tenant key |
| `connection_cache_size` | 100 | The most idle tenant connections kept registered at once. See [Connections](/database/connections#connection-cache-size-bounds-idle-connections-not-open-connections) |
| `storage_prefix` | `"tenants"` | The directory each tenant's files go under on a disk: `{storage_prefix}/{key}/`. See [Tenant storage](/features/storage) |
| `delete_storage_on_deprovision` | empty | Disks whose tenant directory `Tenants::deprovision` deletes after dropping the database. See [Tenant storage](/features/storage#deleting-a-tenant-s-files-on-deprovision) |
| `tenant_url_scheme` | `None` | The scheme of tenant URLs built by `urls`: `http` or `https`. `None` uses `APP_URL`'s. See [Tenant URLs](/features/tenant-urls) |
| `tenant_url_domain` | `None` | The domain tenants are subdomains of in URLs built by `urls`, such as `example.com`. `None` uses `APP_URL`'s host and port |
| `unresolved` | `Unresolved::NotFound` | What a request for an unknown tenant gets: `Unresolved::NotFound` responds `404`, `Unresolved::Central` continues as the central application, with no tenant |
| `not_ready_status` | `503` | The status a request gets for a tenant whose row exists but whose database isn't provisioned yet (`TenantNotReady`). See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants) |
| `tenant_cache_drivers` | empty | Cache drivers the application registered that keep tenants' keys apart, such as its own driver that returns a `TenantStore`. The package's own `tenancy-memory` and `tenancy-redis` drivers always count. Read by the default-cache boot check in database-per-tenant mode |
| `allow_shared_default_cache` | `false` | Lets a database-per-tenant application boot with a default cache store that doesn't keep tenants' keys apart. Set it only when nothing tenant-specific uses the default store. See [Cache, locks and rate limits](/features/cache) |

## `RedisStoreSettings`

The settings of a `tenancy-redis` cache store (the `redis` feature):

| Field | Default | What it does |
|---|---|---|
| `connection` | `"cache"` | The Redis connection for values |
| `lock_connection` | `"default"` | The Redis connection for locks |
| `prefix` | empty | The prefix of every key the store writes. `flush` deletes only keys with this prefix, so it must not be empty. Empty means the application's cache prefix |

```rust
config.cache.add_store("tenant", StoreConfig::custom(cache::REDIS_DRIVER).settings(RedisStoreSettings {
    prefix: "my_app_tenancy:".into(),
    ..RedisStoreSettings::default()
}));
config.cache.default = "tenant".into();
```

## Framework settings the boot check requires

In database-per-tenant mode the application refuses to boot unless every database-backed framework driver is pinned to the central connection, and the default cache store keeps tenants apart. See [Pinning central drivers](/database/pinning-central-drivers) and [Cache, locks and rate limits](/features/cache).
