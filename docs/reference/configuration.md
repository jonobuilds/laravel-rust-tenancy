# Configuration

## Introduction

Every setting the package has lives in one config section, `TenancyConfig`. `TenancyServiceProvider` fills it with the defaults below, and you change what you need in your application's config, which runs after the provider's:

```rust
use laravel::Application;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider};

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

The package itself reads no environment variables. Tenancy settings (the mode, the central connection, the prefix, the rules) are the shape of your deployment, so they're set in `src/app.rs` rather than per environment. The `src/tenancy.rs` that [`tenancy:install`](/guide/installation#or-let-tenancy-install-write-the-setup) writes is your own code, and it reads two settings from the environment: `central_domains` from `TENANCY_CENTRAL_DOMAINS` (comma-separated) and `database_prefix` from `TENANCY_DATABASE_PREFIX`.

This page lists every field, grouped by what you're setting up. The [framework settings the boot check requires](#framework-settings-the-boot-check-requires) are at the end.

## `TenancyConfig`

### The mode and the central application {#mode-and-central}

| Field | Default | What it does |
|---|---|---|
| `mode` | `Mode::Database` | How tenants are isolated: `Mode::Database` (each tenant has its own database, reached through its own connection) or `Mode::SingleDatabase` (tenants share one database, and rows carry a tenant column). See [Choosing a mode](/database/choosing-a-mode) and [Single-database mode](/single-database) |
| `central_domains` | empty | Hosts that serve the central application rather than a tenant, such as `example.com`. Compared after normalising, so case, a port and a trailing dot don't matter |
| `central_connection` | `None` | The connection that holds central data, such as the tenants table, sessions and jobs. `None` uses the application's default connection |
| `tenant_column` | `"tenant_id"` | In single-database mode, the column that holds the tenant key |
| `row_level_security` | `false` | In single-database mode on PostgreSQL, have the server keep each tenant to its own rows. Protect the tables in a migration first. Each tenant then has a connection pool of its own, so set `max_open_tenants` too. See [Row-level security](/database/row-level-security) |
| `row_connection` | `None` | With `row_level_security`, the connection that tenants' connections copy: one to the same database, logged in as a role that policies apply to. `None` uses the application's default connection. See [Central code](/database/row-level-security#central-code) |

### Identifying tenants {#identifying-tenants}

| Field | Default | What it does |
|---|---|---|
| `host_source` | `HostSource::Host` | Where resolvers and central-domain checks read the host. `HostSource::Host` reads the `Host` header (over HTTP/2, `:authority`) and ignores `X-Forwarded-Host`, even from a trusted proxy. `HostSource::ForwardedHost` follows a trusted proxy's first `X-Forwarded-Host`, falling back to `Host`, and refuses a request with more than one value (`AmbiguousHost`, `400`): choose it only when every proxy in front of the application overwrites the header. See [Behind a proxy](/features/custom-domains#behind-a-proxy) |
| `unresolved` | `Unresolved::NotFound` | What a request for an unknown tenant gets: `Unresolved::NotFound` responds `404`, `Unresolved::Central` continues as the central application, with no tenant |
| `reserved_keys` | `www`, `api`, `admin`, `app`, `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs`, `central` | Keys that are never tenants. `TenantKey::parse` refuses them with `ReservedKey` (`404`), so they never resolve, can't be entered and can't be provisioned. Each entry is compared with the key exactly; keys are lower case. See [Reserved keys](/database/creating-and-removing-tenants#reserved-keys) |
| `not_ready_status` | `503` | The status a request gets for a tenant whose row exists but whose database isn't provisioned yet (`TenantNotReady`). See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants) |

### Tenant databases and connections {#tenant-databases}

These apply in database-per-tenant mode.

| Field | Default | What it does |
|---|---|---|
| `template_connection` | `"tenant_template"` | The connection that tenant connections copy, with the database name swapped. See [Connections](/database/connections) |
| `database_prefix` | `"tenant_"` | The prefix of every tenant database's name: tenant `acme` uses database `tenant_acme`. ASCII letters, digits and `_` (otherwise `InvalidDatabasePrefix`). Must not be empty in this mode: the application refuses to boot with `EmptyDatabasePrefix`. The database managers' `from_config` refuse to create or drop any database whose name doesn't start with it |
| `sqlite_directory` | `None` | On SQLite, the absolute path of an existing directory that holds tenant databases: tenant `acme` is `tenant_acme.sqlite` in it. Every file the package creates, opens or deletes is checked to resolve inside it, symlinks included. The application refuses to boot without a usable one (`SqliteDirectory`). Not used by other drivers. See [SQLite](/database/sqlite) |
| `connection_cache_size` | 100 | The most idle tenant connections kept registered at once. See [Connections](/database/connections#connection-cache-size-bounds-idle-connections-not-open-connections) |
| `max_open_tenants` | `None` | The most tenants whose connection pools one process keeps open at once, in use or idle. At the limit, a tenant that isn't connected takes the place of the one idle longest. See [Limiting open tenants](/database/connections#max-open-tenants) |
| `open_tenants_wait` | 5 seconds | How long entering a tenant waits for a place when `max_open_tenants` tenants are in use, before failing with `TenantConnectionsBusy` (`503`) |
| `postgres_extension_schemas` | empty | Schemas in the central PostgreSQL database that hold extensions, which tenants with a schema may use without naming them. Not `public`, nor a name under `database_prefix`. See [Schema per tenant](/database/tenant-schemas#extensions) |
| `migration_lock_timeout` | 30 seconds | How long tenant migrations wait for the tenant's migration lock, on every driver, before failing with `MigrationLockTimeout`, which names the session holding it when the server says. With per-tenant database accounts, also how long creating, rotating, discarding or dropping a tenant's account waits for that tenant's lock. Also how long a command that makes or drops a tenant's database waits for [the drop lock](/database/creating-and-removing-tenants#the-drop-lock). See [PostgreSQL](/database/postgresql#migrations), [MySQL](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes) and [SQLite](/database/sqlite#migrations) |

### Checks on tenant databases {#checks}

These apply in database-per-tenant mode. Turn the first two off only in tests that register connections without a server.

| Field | Default | What it does |
|---|---|---|
| `verify_tenant_database` | `true` | Whether a tenant's connection is checked, when it's first registered, to reach the tenant's database: the package connects once and fails with `DatabaseMismatch` unless the server reports the tenant's database (on SQLite, its file's canonical path). Independent of `check_tenant_readiness`. A tenant that [stores its database identity](/database/database-identity) still has its marker read and compared with both checks off |
| `check_tenant_readiness` | `true` | Whether a tenant's connection is registered for a request only when its database exists and its marker says ready (otherwise `TenantNotReady`), and checked again on `readiness_revalidate_interval`. It needs a connection to the tenant's database. Turning it off also turns off the [maintenance](/features/maintenance) check, which reads the same marker. See [Not-ready tenants](/database/creating-and-removing-tenants#not-ready-tenants) |
| `readiness_revalidate_interval` | 30 seconds | How long a registered tenant connection is trusted before the next scope entry checks its database again (still ready, with the same identity in its marker). A failed query on it also makes the next entry check. On SQLite the file's path and inode are also checked on every entry. See [Readiness is per process](/database/creating-and-removing-tenants#readiness-is-per-process) |
| `require_database_identity` | `false` | Refuse a tenant that doesn't [store its database identity](/database/database-identity), with `DatabaseIdentityRequired`: it isn't served, and no database is made for it. Off, such a tenant is served whatever database has its name |
| `check_tenant_maintenance_per_request` | `false` | Read a tenant's [maintenance](/features/maintenance) state on every request and job, with one query on its connection. Off, each process reads it with the rest of the marker, at registration and every `readiness_revalidate_interval`, so `tenants:down` reaches other processes within that interval |

### Per-tenant database accounts {#per-tenant-database-accounts}

| Field | Default | What it does |
|---|---|---|
| `tenant_database_users` | `false` | In database-per-tenant mode, give each tenant its own database account and connect tenants as it: on MySQL [a user per tenant](/database/mysql#a-mysql-user-per-tenant), granted that database only; on PostgreSQL 16 or later [a role per tenant](/database/postgresql#a-postgresql-role-per-tenant). Needs `tenant_users::migrations()`. On MySQL the central connection's user needs `CREATE USER` and `GRANT OPTION` on the tenant databases. On PostgreSQL the template connection's role becomes the admin account and needs `CREATEDB` and `CREATEROLE`; the application refuses to boot on an older server or without `CREATEROLE`. Refused on SQLite, which has no accounts, and in single-database mode |
| `mysql_tenant_users` | `false` | Deprecated: the older name of `tenant_database_users`. Either one turns the switch on, but this one only with MySQL tenant connections: on another driver the application refuses to boot (`MySqlTenantUsers`) |
| `mysql_tenant_user_host` | `"%"` | The host part of tenants' MySQL accounts, such as `%`, `10.0.%` or `localhost` |
| `tenant_user_prefix` | `"tnt_"` | The start of tenants' account names, followed by 12 random letters and digits: 1 to 20 lowercase letters, digits or `_` on MySQL, and 1 to 18 on PostgreSQL, where the login roles add `_1` or `_2` |
| `tenant_user_passwords` | `TenantUserPasswords::Scram` | How a PostgreSQL tenant role's password is sent to the server: `Scram`, a SCRAM-SHA-256 verifier the package computes, so the password itself never reaches the server; or `Plaintext`, the password itself, for a server that accepts nothing else, such as [Laravel Cloud's Serverless Postgres (Neon)](/database/postgresql#laravel-cloud-and-neon). `Plaintext` needs the template connection to use `sslmode=verify-full` or a server on loopback (or a Unix socket); the application refuses to boot otherwise, with no override. A registered [database server](/database/database-servers) reached with `--insecure-plaintext` off loopback is refused when it's added, and wherever a password would be set on it. MySQL ignores it |
| `postgres_login_suffix` | `""` | What a PostgreSQL proxy needs at the end of every login name to route it, such as PlanetScale's `.` and branch ID. Needs `tenant_database_users`, and the template connection's user name must end with it; the application refuses to boot otherwise. See [Login names with a suffix](/database/postgresql#login-suffix) |
| `mysql_tenant_user_prefix` | `"tnt_"` | Deprecated: the older name of `tenant_user_prefix`, used only while `tenant_user_prefix` is left at its default |
| `sql_backstop` | `true` | Whether the SQL backstop runs on MySQL and SQLite tenant connections (refusing statements that name another database). It can be turned off only with a user per tenant on MySQL, where the server refuses other databases itself; the application refuses to boot otherwise, and in single-database mode. On PostgreSQL tenant connections the refusal of server-wide statements always runs, whatever this says. See [MySQL](/database/mysql#the-sql-backstop) |

There is also a hidden `tenant_temporary_tables` field. It isn't available: the application refuses to boot with it on, on every driver (`PostgresTenantRoles`), because a temporary object can shadow what a `SECURITY DEFINER` routine owned by the admin account looks up. See [Known limits](/project/known-limits#database-per-tenant).

### Pending databases {#pending-databases}

| Field | Default | What it does |
|---|---|---|
| `pending_pool_size` | `0` | How many [pending databases](/database/pending-databases) `tenants:pending-create --fill` keeps made and migrated ahead of time, so `Tenants::provision_from_pending` can hand one to a new tenant by renaming it. `0` turns the pool off. Database-per-tenant mode only: above `0`, the application refuses to boot in single-database mode, or with a pending prefix that clashes (`PendingDatabases`) |
| `pending_database_prefix` | `"pending_"` | The prefix of pending databases' names, followed by 24 random lowercase letters and digits. ASCII letters, digits and `_`, and not empty. Neither it nor `database_prefix` may start with the other (compared without case), so no tenant key names a pending database. The central and template connections' databases must not start with it, and a pending name must fit the driver's limit. Checked at boot when the pool is on, and before every pending operation |

### Tenant tables {#tenant-tables}

| Field | Default | What it does |
|---|---|---|
| `tenant_tables` | empty | Tables that exist only in tenant databases, in addition to the tables of models declared with `tenant_model!` or `belongs_to_tenant!`. List tables reached only through raw SQL here |
| `shared_tables` | empty | Tenant tables whose name also exists in the central database on purpose, such as `users`. `CentralTableRule::Always` doesn't refuse them on the central connection. `CentralTableRule::WhileInTenantScope` ignores this list: inside a tenant scope, reach a central table through `tenancy::central` |
| `central_table_rule` | `CentralTableRule::WhileInTenantScope` | In database-per-tenant mode, when a query on the central connection that names a tenant table is refused: `WhileInTenantScope` while a tenant scope is active, `Always` always (except `shared_tables`). See [the central-connection rule](/database/tenant-tables#the-central-connection-rule) |
| `unscoped_connection` | `None` | In database-per-tenant mode, the connection that code outside every scope is left on, whose queries are refused with `UnscopedQuery`. Set it with `TenancyConfig::refuse_unscoped_queries(config)`, which also makes it the default connection. See [Refusing every query outside a scope](/database/tenant-tables#refusing-unscoped-queries) |

### Cache {#cache}

| Field | Default | What it does |
|---|---|---|
| `tenant_cache_drivers` | empty | Cache drivers the application registered that keep tenants' keys apart, such as its own driver that returns a `TenantStore`. The package's own `tenancy-memory`, `tenancy-database` and `tenancy-redis` drivers always count. Read by the default-cache boot check |
| `allow_shared_default_cache` | `false` | Lets the application boot, in either mode, with a default cache store that doesn't keep tenants' keys apart. Off, the application refuses to boot with `SharedDefaultCacheStore`, because framework features that cache through the default store would be shared between tenants: login throttling (a success on one tenant resets another's count), isolated commands' locks, password resets, rate limiting and `remember`. On, it logs a warning at boot. Set it only when nothing tenant-specific uses the default store. See [Cache, locks and rate limits](/features/cache) |

### Sessions {#sessions}

| Field | Default | What it does |
|---|---|---|
| `allow_unbound_stateful_api` | `false` | Lets the application boot with Laravel's `stateful_api()` on and `api` routes that don't have `BindSessionToTenant`. Off, it refuses to boot with `UnboundStatefulApi`, because a session of one tenant would be accepted on another's API. Set it only when every such route refuses other tenants' sessions in some other way. See [API routes that use the session](/features/authentication#stateful-api) |
| `sessions_in_tenant_database` | `false` | In database-per-tenant mode, keep each tenant's database sessions in its own database. See [Keeping sessions in the tenant's database](/features/sessions#sessions-in-the-tenant-database) |

### Storage {#storage}

| Field | Default | What it does |
|---|---|---|
| `storage_prefix` | `"tenants"` | The directory each tenant's files go under on a disk: `{storage_prefix}/{key}/`. An empty value puts each tenant's directory at the disk's root. See [Tenant storage](/features/storage) |
| `tenant_disks` | empty | Disks a tenant can have of its own, each with the function that finds a tenant's. Open one with `storage::open`. See [Giving a tenant a disk of its own](/features/storage#own-disk) |
| `tenant_reverb` | `None` | Finds the Reverb application of a tenant that has its own. See [Giving a tenant its own Reverb application](/features/broadcasting#own-reverb) |
| `migrate_fresh_drops_tenants` | `false` | In database-per-tenant mode, makes `migrate:fresh` drop every tenant's database, and every pending one, before the central tables. See [Starting the whole application over](/database/seeding-and-fresh#migrate-fresh-drops-tenants) |
| `delete_storage_on_deprovision` | empty | Disks whose tenant directory `Tenants::deprovision` (and `tenants:drop-database`) deletes after dropping the database. Empty: files are kept. See [Tenant storage](/features/storage#deleting-a-tenant-s-files-on-deprovision) |

### Tenant URLs {#tenant-urls}

| Field | Default | What it does |
|---|---|---|
| `tenant_url_scheme` | `None` | The scheme of tenant URLs built outside a request by `urls`: `http` or `https`. `None` uses `APP_URL`'s. See [Tenant URLs](/features/tenant-urls) |
| `tenant_url_domain` | `None` | The domain tenants are subdomains of in URLs built by `urls`, such as `example.com`, with a port if needed. `None` uses `APP_URL`'s host and port |

## `DatabaseStoreSettings` {#databasestoresettings}

The settings of a `tenancy-database` cache store. All are optional:

| Field | Default | What it does |
|---|---|---|
| `connection` | empty | The connection holding both tables. Empty means the central connection: `central_connection`, or the default connection. It must be configured in `config.database.connections` and not be `template_connection`: the store refuses a tenant's connection |
| `table` | `"cache"` | The values' table |
| `lock_table` | `"cache_locks"` | The locks' table |

Keys and lock names are up to `cache::MAX_KEY_LENGTH` (255) characters with the tenant's segment and the cache prefix. Longer ones are stored as a hash.

```rust
config.cache.add_store("tenant", StoreConfig::custom(cache::DATABASE_DRIVER).settings(DatabaseStoreSettings {
    table: "tenant_cache".into(),
    ..DatabaseStoreSettings::default()
}));
config.cache.default = "tenant".into();
```

## `RedisStoreSettings`

The settings of a `tenancy-redis` cache store (the `redis` feature):

| Field | Default | What it does |
|---|---|---|
| `connection` | `"cache"` | The Redis connection for values |
| `lock_connection` | `"default"` | The Redis connection for locks |
| `prefix` | empty | The prefix of every key the store writes. `flush` deletes only keys with this prefix, so it must not be empty. Empty means the application's cache prefix; if that's empty too, the store fails with `EmptyCachePrefix` |

```rust
config.cache.add_store("tenant", StoreConfig::custom(cache::REDIS_DRIVER).settings(RedisStoreSettings {
    prefix: "my_app_tenancy:".into(),
    ..RedisStoreSettings::default()
}));
config.cache.default = "tenant".into();
```

## Framework settings the boot check requires

In database-per-tenant mode the application refuses to boot unless every database-backed framework driver is pinned to the central connection (`CentralConnectionsUnset`). In either mode it refuses to boot unless the default cache store keeps tenants apart (`SharedDefaultCacheStore`). See [Pinning central drivers](/database/pinning-central-drivers) and [Cache, locks and rate limits](/features/cache).
