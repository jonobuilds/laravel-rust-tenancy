use laravel::http::StatusCode;

/// The errors this package returns, wrapped in a [`laravel::Error`].
///
/// Find one in a returned error with [`laravel::Error::downcast_ref`]:
///
/// ```
/// use laravel_rust_tenancy::{TenancyError, TenantKey};
///
/// let error = TenantKey::parse("../etc").unwrap_err();
///
/// assert!(matches!(
///     error.downcast_ref::<TenancyError>(),
///     Some(TenancyError::InvalidKey { .. })
/// ));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TenancyError {
    /// Tenant-scoped work ran with no current tenant.
    ///
    /// This is a bug in the calling code rather than a bad request, so it renders as `500`.
    #[error("no tenant is set; run tenant-scoped work inside `tenancy::run`")]
    NoTenant,

    /// A tenant key isn't 1 to 64 lowercase ASCII letters, digits, `_` or `-`.
    #[error(
        "invalid tenant key `{key}`: expected 1 to 64 lowercase ASCII letters, digits, `_` or `-` (`[a-z0-9_-]`)"
    )]
    InvalidKey {
        /// The rejected key, truncated to 64 characters.
        key: String,
    },

    /// The key is one the application reserves
    /// ([`TenancyConfig::reserved_keys`](crate::TenancyConfig::reserved_keys)), such as `www`: it
    /// never names a tenant. Renders as `404`, like an unknown tenant.
    #[error("`{key}` is a reserved name and can't be a tenant key")]
    ReservedKey {
        /// The key.
        key: String,
    },

    /// No tenant matches the request, and the application responds `404` to unknown tenants.
    #[error("no tenant matches this request")]
    TenantNotFound,

    /// The route is for tenants and the request came to a central domain, or the route is
    /// central and the request came to another host.
    #[error("this route isn't available on this host")]
    WrongDomain,

    /// The request's host can't be read unambiguously: it carries more than one `Host` header,
    /// or, with [`HostSource::ForwardedHost`](crate::HostSource::ForwardedHost), more than one
    /// `X-Forwarded-Host` value. Renders as `400`.
    #[error("the request carries more than one `{header}` value")]
    AmbiguousHost {
        /// The header.
        header: &'static str,
    },

    /// Work run for several tenants ([`TenantResults::into_result`]) failed for these tenants.
    /// Each failure was logged with its tenant. Renders as `500`.
    ///
    /// [`TenantResults::into_result`]: crate::TenantResults::into_result
    #[error("{} tenants failed: {}", keys.len(), keys.join(", "))]
    TenantsFailed {
        /// The keys of the tenants that failed, in key order.
        keys: Vec<String>,
    },

    /// [`QueryResolver`](crate::resolvers::QueryResolver) found its query parameter more than
    /// once in the request's URL, so the package won't choose a tenant. Renders as `400`.
    #[error("the request's URL carries the `{name}` query parameter more than once")]
    AmbiguousTenantParameter {
        /// The parameter.
        name: String,
    },

    /// [`CookieResolver`](crate::resolvers::CookieResolver) found its cookie more than once in
    /// the request, as when two paths or domains set it, so the package won't choose a tenant.
    /// Renders as `400`.
    #[error("the request carries the `{name}` cookie more than once")]
    AmbiguousTenantCookie {
        /// The cookie.
        name: String,
    },

    /// A central-only route was reached, but no central domains are configured, so the package
    /// can't tell central requests apart.
    #[error("`EnsureCentral` needs `TenancyConfig::central_domains` to be set")]
    NoCentralDomains,

    /// The application didn't add [`TenancyServiceProvider`](crate::TenancyServiceProvider).
    #[error(
        "the `TenancyConfig` section isn't set; add `TenancyServiceProvider` to the application"
    )]
    NotConfigured,

    /// The current tenant isn't of the type that [`tenancy::current`](crate::tenancy::current)
    /// asked for.
    #[error("the current tenant is not a `{expected}`")]
    WrongTenantType {
        /// The requested type's name.
        expected: &'static str,
    },

    /// In database-per-tenant mode, database-backed framework drivers have no explicit
    /// connection, so they would follow the tenant connection inside tenant scopes.
    #[error(
        "database-per-tenant mode needs these framework drivers pinned to a central connection, \
         or they would store central data in tenant databases: {}",
        settings.join("; ")
    )]
    CentralConnectionsUnset {
        /// Each missing setting, with how to set it.
        settings: Vec<String>,
    },

    /// A query ran on a tenant's connection outside that tenant's scope, such as a `for_tenant()`
    /// builder awaited after its scope ended, or a task that kept the connection but lost the
    /// scope.
    #[error(
        "a query on the tenant connection `{connection}` ran outside that tenant's scope; run it inside `tenancy::run`, or wrap streams with `tenancy::stream` and tasks with `tenancy::spawn`"
    )]
    TenantConnectionOutsideScope {
        /// The tenant connection.
        connection: String,
    },

    /// `testing::with_tenant_database` found the test tenant's database already there, such as one
    /// left by an interrupted run. It refuses to reuse it.
    #[error(
        "the test tenant database `{database}` already exists; drop it with `tenants:drop-database --orphan`, or use another key"
    )]
    TestDatabaseExists {
        /// The database name.
        database: String,
    },

    /// A per-tenant database command ran outside database-per-tenant mode.
    #[error(
        "`{command}` only runs in database-per-tenant mode (`Mode::Database`); this application is in {mode:?} mode"
    )]
    RequiresDatabaseMode {
        /// The command.
        command: &'static str,
        /// The configured mode.
        mode: crate::Mode,
    },

    /// A request to a route behind `ValidateTenantSignature` had an invalid or expired signature.
    #[error("this URL's signature is invalid or has expired")]
    InvalidSignature,

    /// A tenant-signed URL was used for another tenant, or carried no tenant.
    #[error("this signed URL belongs to another tenant")]
    SignedUrlTenantMismatch,

    /// A route parameter passed to a tenant-signed URL helper was named `_tenant`.
    #[error("`_tenant` is reserved in tenant-signed URLs: give the parameter another name")]
    SignedUrlParameterReserved,

    /// `_tenant` is in the application's `signed_url_ignore`, so clients could change it.
    #[error(
        "`_tenant` is listed in `app.signed_url_ignore`, so a client could change a signed URL's tenant: remove it"
    )]
    SignedUrlTenantIgnored,

    /// The default cache store doesn't keep tenants' keys apart, in either mode.
    #[error(
        "the default cache store `{store}` isn't a TenantStore, so every tenant shares it: login \
         throttling counts per email across tenants, and a successful login on one tenant resets \
         another tenant's count (a throttling bypass); isolated commands' locks, password-reset \
         entries and rate limits are shared too. Make a TenantStore the default in \
         `with_config`: `config.cache.add_store(\"tenant\", \
         StoreConfig::custom(laravel_rust_tenancy::cache::DATABASE_DRIVER)); \
         config.cache.default = \"tenant\".into();` (or `MEMORY_DRIVER`, `REDIS_DRIVER`, or your \
         own tenant-scoped driver listed in `tenant_cache_drivers`). To share the store \
         deliberately, set `allow_shared_default_cache = true` on the tenancy config"
    )]
    SharedDefaultCacheStore {
        /// The default store's name.
        store: String,
    },

    /// `stateful_api()` is on, and `api` routes don't have `BindSessionToTenant`.
    #[error(
        "`stateful_api()` lets API routes sign in with the session, and these don't bind it to the \
         tenant, so a session of one tenant would be accepted on another: {}. Add \
         `BindSessionToTenant` to them, after `InitializeTenancy` or `EnsureCentral`. If they \
         refuse other tenants' sessions in some other way, set `allow_unbound_stateful_api = \
         true` on the tenancy config",
        routes.join(", ")
    )]
    UnboundStatefulApi {
        /// The routes, such as `GET /api/projects`.
        routes: Vec<String>,
    },

    /// The default workflow store isn't a `tenancy` store, so every tenant would share one set of
    /// wait tokens and unique keys, and could find, resume and cancel each other's runs. The
    /// provider wraps the default itself; this means the application's config chose another
    /// default after it.
    #[error(
        "the default workflow store `{store}` isn't tenant-aware, so tenants would share wait \
         tokens and unique keys and could resume or cancel each other's runs. Your config set \
         `config.workflow.default` after the tenancy provider wrapped it: add \
         `laravel_rust_tenancy::workflows::configure(config);` after that line"
    )]
    WorkflowStoreNotTenantAware {
        /// The default store's name.
        store: String,
    },

    /// A workflow was started or resumed where the tenant scope had been lost: inside
    /// `db::transaction` (the framework starts and resumes after the commit, in a task of its
    /// own), in a task spawned without `tenancy::spawn`, or in a workflow step of a tenant's run
    /// that isn't wrapped in `workflows::as_tenant`.
    #[error(
        "a workflow was started or resumed outside the tenant scope it belongs to (inside \
         `db::transaction`, a spawned task, or a workflow step not wrapped in \
         `workflows::as_tenant`): start and resume outside the transaction, use `tenancy::spawn`, \
         wrap the step in `as_tenant`, or wrap central work in `tenancy::central`"
    )]
    WorkflowScopeLost,

    /// A workflow was started, resumed, looked up or cancelled with no tenancy scope at all. The
    /// tenant-aware store never treats a missing scope as central: central code runs inside
    /// `tenancy::central` (a central route behind `EnsureCentral` does), and tenant code inside its
    /// tenant's scope. The framework's own `workflow:*` commands are the only exception.
    #[error(
        "a workflow was started, resumed, looked up or cancelled with no tenancy scope: wrap \
         central code in `tenancy::central` (or put its route behind `EnsureCentral`), keep tenant \
         code in its tenant's scope (`tenancy::spawn` for spawned tasks, `workflows::as_tenant` \
         for steps), and start or resume after `db::transaction`, not inside it"
    )]
    WorkflowWithoutScope,

    /// A workflow attribute would collide with one the tenant-aware store keeps for itself
    /// (`tenancy.segment` or `tenant`, in any letter case, which MySQL's collation treats as the
    /// same name).
    #[error(
        "the workflow attribute `{name}` is reserved by the tenant-aware workflow store \
         (`tenancy.segment` and `tenant`, in any letter case): use another name"
    )]
    ReservedWorkflowAttribute {
        /// The attribute's name, as the workflow set it.
        name: String,
    },

    /// A workflow attribute's name or value is longer than the 255 characters the framework's
    /// `workflow_attributes` table holds.
    #[error(
        "the workflow attribute `{name}` is longer than 255 characters (its name or its value); \
         the workflow attributes table can't hold it"
    )]
    WorkflowAttributeTooLong {
        /// The attribute's name, cut to 64 characters.
        name: String,
    },

    /// `workflows::central_resume_url` or `central_webhook_url` was called inside a tenant scope.
    #[error(
        "a central workflow link was built inside a tenant scope; build tenants' links with \
         `workflows::resume_url` and `webhook_url`, and central links in central code"
    )]
    CentralWorkflowLinkInTenant,

    /// `workflows::resume_unsegmented` was called inside a tenant scope. Runs from before the
    /// tenant-aware workflow store belong to no tenant, so only central code may resume them.
    #[error(
        "a tenant can't resume a run from before the tenant-aware workflow store; call \
         `workflows::resume_unsegmented` from central code"
    )]
    UnsegmentedResumeFromTenant,

    /// A `tenancy-redis` cache store was configured without a key prefix, so `flush` couldn't
    /// tell its keys from others in the same Redis database.
    #[error("the `tenancy-redis` cache store `{store}` needs a non-empty key prefix")]
    EmptyCachePrefix {
        /// The store's name.
        store: String,
    },

    /// The configured database prefix isn't ASCII letters, digits and `_`.
    #[error("invalid tenant database prefix `{prefix}`: expected ASCII letters, digits and `_`")]
    InvalidDatabasePrefix {
        /// The rejected prefix.
        prefix: String,
    },

    /// A tenant database name would be longer than the tenant driver allows.
    #[error("tenant database name `{name}` is longer than {limit} bytes")]
    DatabaseNameTooLong {
        /// The name that was too long.
        name: String,
        /// The driver's limit.
        limit: usize,
    },

    /// A database manager refused to touch a database outside its prefix.
    #[error(
        "refusing to {action} database `{database}`: it doesn't start with the prefix `{prefix}`"
    )]
    OutsidePrefix {
        /// `create` or `drop`.
        action: &'static str,
        /// The database that was refused.
        database: String,
        /// The prefix the manager is restricted to.
        prefix: String,
    },

    /// A database name contains characters outside ASCII letters, digits, `_` and `-`.
    #[error("invalid database name `{name}`")]
    InvalidDatabaseName {
        /// The rejected name.
        name: String,
    },

    /// The template connection can't be copied for a tenant.
    #[error("template connection `{connection}` can't be used for tenants: {reason}")]
    UnsupportedTemplate {
        /// The template connection's name.
        connection: String,
        /// Why it can't be used.
        reason: String,
    },

    /// A tenant's connection name is already a configured connection, such as the central one.
    #[error("tenant connection name `{name}` is already a configured connection")]
    ConnectionNameTaken {
        /// The name.
        name: String,
    },

    /// The application's finder doesn't implement
    /// [`TenantFinder::chunk`](crate::resolvers::TenantFinder::chunk), so tenants can't be
    /// enumerated.
    #[error("the tenant finder can't enumerate tenants; implement `TenantFinder::chunk`")]
    NotEnumerable,

    /// A finder asked for one key returned a tenant with another, such as a lookup that matched
    /// by a case- or accent-insensitive collation. Refused: a key never runs as another tenant.
    #[error("the tenant finder returned tenant `{returned}` when asked for `{requested}`")]
    FinderReturnedOtherTenant {
        /// The key asked for.
        requested: String,
        /// The key of the tenant it returned.
        returned: String,
    },

    /// A finder's chunk wasn't in ascending key order after its cursor.
    #[error("tenant finder chunk out of order: `{key}` doesn't sort after `{after}`")]
    ChunkOutOfOrder {
        /// The cursor the chunk had to follow.
        after: String,
        /// The key that didn't.
        key: String,
    },

    /// A model row belongs to another tenant, or a write would move it to another tenant.
    ///
    /// Renders as `404`, so a request can't learn that another tenant's row exists.
    #[error("the row belongs to another tenant")]
    WrongTenant,

    /// The current tenant has no row with the key a [`TenantRef`](crate::models::TenantRef) holds.
    #[error("the current tenant has no such row")]
    TenantRowNotFound,

    /// The session belongs to another tenant, or to the central application. The session was
    /// invalidated. See [`BindSessionToTenant`](crate::middleware::BindSessionToTenant).
    #[error("this session belongs to another tenant")]
    SessionTenantMismatch,

    /// A new tenant connection reached a different database than the tenant's.
    #[error("tenant connection reached database {actual:?}, expected `{expected}`")]
    DatabaseMismatch {
        /// The tenant's database.
        expected: String,
        /// The database the server reported.
        actual: Option<String>,
    },

    /// In database-per-tenant mode, `database_prefix` is empty, so tenant keys would name
    /// databases directly, and the database manager would have no prefix to restrict it.
    #[error("database-per-tenant mode needs a non-empty `TenancyConfig::database_prefix`")]
    EmptyDatabasePrefix,

    /// A tenant's database is the central connection's database.
    #[error("tenant database `{database}` is the central database")]
    TenantIsCentral {
        /// The database.
        database: String,
    },

    /// Two tenants' `connection_name()` is the same name, which is already registered for the
    /// other tenant.
    #[error(
        "tenant connection `{name}` is registered for tenant `{registered}` (database `{database}`), not `{key}`"
    )]
    ConnectionNameConflict {
        /// The connection name.
        name: String,
        /// The tenant it's registered for.
        registered: String,
        /// That tenant's database.
        database: String,
        /// The tenant that asked for it.
        key: String,
    },

    /// The signed-in user doesn't belong to the current tenant. The user was logged out and the
    /// session invalidated. See [`EnsureUserBelongsToTenant`](crate::auth::EnsureUserBelongsToTenant).
    #[error("the signed-in user doesn't belong to this tenant")]
    UserTenantMismatch,

    /// A tenant tried to flush a [`TenantStore`](crate::cache::TenantStore), which would remove
    /// every tenant's entries.
    #[error("a tenant can't flush the shared cache store; flush from central code")]
    TenantFlush,

    /// A [`TenantStore`](crate::cache::TenantStore) lock was taken under an owner that already
    /// holds a lock of the same name in another tenant, or centrally while a tenant holds it.
    /// The store records which tenant each owner's lock belongs to, so a release outside the scope
    /// frees the right one; one owner can't hold the same lock in two places. Take a new
    /// [`Lock`](laravel::cache::Lock) for each tenant instead of reusing one.
    #[error(
        "the cache lock `{name}` is already held under this owner in another tenant; take a new \
         lock for each tenant instead of reusing one"
    )]
    LockOwnerInAnotherTenant {
        /// The lock's name, without the tenant's segment.
        name: String,
    },

    /// In single-database mode, inside a tenant scope, a write to a tenant table that the package
    /// can't recognise as tenant-checked was refused, or a statement it can't read at all (a read
    /// too, whatever it names). `table` is the first tenant table the statement names, or
    /// `(none named)`.
    #[error("refused a statement inside a tenant scope (tenant table `{table}`): {reason}")]
    UncheckedTenantWrite {
        /// The table.
        table: String,
        /// Why it was refused.
        reason: &'static str,
    },

    /// No tenant key is in scope, but the default connection reaches a tenant's database, as in a
    /// task from `laravel::task::spawn` inside a tenant scope.
    #[error(
        "connection `{connection}` is a tenant's, but no tenant is in scope; spawn with `tenancy::spawn`"
    )]
    TenantConnectionWithoutTenant {
        /// The connection.
        connection: String,
    },

    /// Tenant-scoped code ran inside a tenant scope, but the default connection isn't the
    /// tenant's, as when the framework runs a job inline in a fresh context.
    #[error(
        "tenant `{key}` is in scope but queries would use connection `{actual}`, not `{expected}`"
    )]
    ScopeConnectionMismatch {
        /// The tenant in scope.
        key: String,
        /// The tenant's connection.
        expected: String,
        /// The default connection in effect.
        actual: String,
    },

    /// In database-per-tenant mode, a query on the central connection named a tenant table. See
    /// [`CentralTableRule`](crate::CentralTableRule).
    #[error(
        "refused a query on the central connection `{connection}` that names tenant table `{table}`"
    )]
    TenantTableOnCentral {
        /// The tenant table.
        table: String,
        /// The central connection.
        connection: String,
    },

    /// With [`TenancyConfig::unscoped_connection`](crate::TenancyConfig::unscoped_connection) set,
    /// a query ran neither as a tenant nor inside [`tenancy::central`](crate::tenancy::central).
    #[error(
        "refused a query outside every tenancy scope (on `{connection}`): run it as a tenant, or inside `tenancy::central`; give the framework's `migrate` and `db:seed` `--database` with the central connection's name"
    )]
    UnscopedQuery {
        /// The connection the query was on.
        connection: String,
    },

    /// [`TenancyConfig::unscoped_connection`](crate::TenancyConfig::unscoped_connection) can't be
    /// used as it's set. The application doesn't boot.
    #[error("`TenancyConfig::unscoped_connection` (`{connection}`) can't be used: {reason}")]
    UnscopedConnection {
        /// The connection.
        connection: String,
        /// Why it can't be used.
        reason: &'static str,
    },

    /// `BindSessionToTenant` ran before any tenant or central decision, so it couldn't tell which
    /// tenant the session belongs to. Put `InitializeTenancy` or `EnsureCentral` before it.
    #[error(
        "`BindSessionToTenant` ran before `InitializeTenancy` or `EnsureCentral`; put one of them first"
    )]
    NoTenancyDecision,

    /// `BindSessionToTenant` ran before `StartSession`, so the session wasn't bound to a tenant.
    /// The request ran without the browser's session.
    #[error("`BindSessionToTenant` ran before `StartSession`; put `StartSession` first")]
    SessionStartedAfterBinding,

    /// With [`sessions_in_tenant_database`](crate::TenancyConfig::sessions_in_tenant_database) on,
    /// the session was read before the tenant was known, so from another database than the
    /// tenant's. Put `InitializeTenancy` before `StartSession`, at the start of the `web` group.
    #[error(
        "the session started before `InitializeTenancy`, so it isn't from the tenant's database; \
         put `InitializeTenancy` at the start of the `web` group"
    )]
    SessionStartedBeforeTenancy,

    /// [`sessions_in_tenant_database`](crate::TenancyConfig::sessions_in_tenant_database) is on
    /// with settings it can't work with.
    #[error("`sessions_in_tenant_database` can't be used: {reason}")]
    TenantSessions {
        /// What's wrong.
        reason: &'static str,
    },

    /// An operation for one driver was given a connection to another.
    #[error("connection `{connection}` isn't {expected}; {operation} needs {expected}")]
    WrongDriver {
        /// The connection's name.
        connection: String,
        /// What needed the driver.
        operation: &'static str,
        /// The driver it needed.
        expected: &'static str,
    },

    /// In database-per-tenant mode, the central and template connections use different drivers.
    #[error(
        "the central connection uses {central} but the template connection uses {tenant}; mixed central and tenant drivers aren't supported"
    )]
    MixedDrivers {
        /// The central connection's driver.
        central: String,
        /// The template connection's driver.
        tenant: String,
    },

    /// A connection uses a driver this build of the package wasn't compiled for.
    #[error(
        "connection `{connection}` uses {driver}; enable the `{feature}` feature of laravel-rust-tenancy"
    )]
    DriverNotEnabled {
        /// The connection's name.
        connection: String,
        /// Its driver.
        driver: String,
        /// The package feature that enables it.
        feature: &'static str,
    },

    /// A connection uses a driver the package doesn't support, such as MariaDB.
    #[error("connection `{connection}` uses {driver}, which laravel-rust-tenancy doesn't support")]
    UnsupportedDriver {
        /// The connection's name.
        connection: String,
        /// Its driver.
        driver: String,
    },

    /// SQLite tenants need [`TenancyConfig::sqlite_directory`](crate::TenancyConfig::sqlite_directory),
    /// and it isn't usable.
    #[error("`TenancyConfig::sqlite_directory` {reason}")]
    SqliteDirectory {
        /// What's wrong with it.
        reason: String,
    },

    /// An SQLite tenant file doesn't resolve to a regular file inside the configured directory,
    /// such as a symlink, or a path that leaves it.
    #[error("refusing to use `{path}`: it isn't a regular file inside `{directory}`")]
    OutsideDirectory {
        /// The path that was refused.
        path: String,
        /// The configured directory.
        directory: String,
    },

    /// A tenant migration failed on a driver that can't roll back schema changes (MySQL), so
    /// some of its changes may have been applied. It's reported, and later runs refuse to
    /// continue, until it's repaired by hand and its row in `tenant_migrations` is deleted.
    #[error(
        "tenant migration `{migration}` is partially applied: it failed on a database that can't roll back schema changes; repair the schema by hand, then delete its row from `tenant_migrations`"
    )]
    PartiallyApplied {
        /// The migration's name.
        migration: String,
    },

    /// The tenant's row exists but its database isn't ready: it doesn't exist,
    /// [`Tenants::provision`](crate::Tenants::provision) hasn't finished, or a deprovision has
    /// started dropping it. Renders as `503` by default; see
    /// [`TenancyConfig::not_ready_status`](crate::TenancyConfig::not_ready_status).
    #[error("tenant `{key}` isn't ready: its database isn't provisioned yet, or is being dropped")]
    TenantNotReady {
        /// The tenant's key.
        key: String,
    },

    /// The tenant asks for a schema ([`Isolation::Schema`](crate::Isolation::Schema)) and can't have
    /// one. It isn't served or provisioned.
    #[error("tenant `{key}` can't have a schema: {reason}")]
    TenantSchema {
        /// The tenant's key.
        key: String,
        /// What's wrong, and what to do.
        reason: String,
    },

    /// Row-level security ([`rls`](crate::rls)) can't work as configured, or a migration asked for
    /// what it can't do. No tenant is entered until it can.
    #[error("row-level security can't be used: {reason}")]
    RowLevelSecurity {
        /// What's wrong, and what to do.
        reason: String,
    },

    /// The tenant doesn't store its database's identity, and
    /// [`TenancyConfig::require_database_identity`](crate::TenancyConfig::require_database_identity)
    /// is on. It isn't served or provisioned.
    #[error(
        "tenant `{key}` doesn't store its database's identity, which `require_database_identity` \
         asks for: return it from `Tenant::database_identity`, and write it in the finder's \
         `store_database_identity`"
    )]
    DatabaseIdentityRequired {
        /// The tenant's key.
        key: String,
    },

    /// The tenant's database exists, but its marker's identity isn't the one the application
    /// stored for the tenant ([`Tenant::database_identity`](crate::Tenant::database_identity)),
    /// or the application stored none and a database exists under the tenant's name. The database
    /// belongs to someone else, typically an earlier tenant with the same key whose database
    /// wasn't dropped. It's refused, never served or migrated. Renders as `500`: an operator
    /// must check the database and drop it (`tenants:drop-database --orphan`) or, if it's this
    /// tenant's, record its identity (`tenants:record-identity`).
    ///
    /// When `recorded` is `false` the tenant has no identity recorded at all. That's what an
    /// upgrade to 0.1.0-beta.4 looks like before `tenants:record-identity` runs, and the
    /// message says so and names the command.
    #[error("{}", identity_message(key, database, *recorded))]
    DatabaseIdentityMismatch {
        /// The tenant's key.
        key: String,
        /// The database.
        database: String,
        /// Whether the tenant had an identity recorded (a different one), rather than none.
        recorded: bool,
    },

    /// A destructive or data-reading operation (deprovisioning, scheduled deletion,
    /// `tenants:drop-database`, `tenants:restore`, `tenants:backup`, `tenants:usage`) found a
    /// database under the tenant's name, on the server the tenant names, that it can't prove is
    /// the tenant's: its marker doesn't carry the identity stored for the tenant, it has no
    /// marker, or it's a pending database. Nothing was dropped, cleared or read. Typically the
    /// tenant's row was changed to name another server, where a database of the same name
    /// belongs to someone else. Renders as `500`: an operator must check the database.
    #[error("{}", not_owned_message(key, database, operation, stored.as_deref(), marker.as_deref(), found.as_deref()))]
    DatabaseNotOwned {
        /// The tenant's key.
        key: String,
        /// The database.
        database: String,
        /// What was refused, such as `tenants:drop-database`.
        operation: String,
        /// The identity stored for the tenant, if any. `None` also for an orphan, or an
        /// application that doesn't track identities.
        stored: Option<String>,
        /// The marker's status (`ready`, `provisioning`, `pending`), or `None` when the database
        /// has no marker.
        marker: Option<String>,
        /// The identity the marker carries, if any.
        found: Option<String>,
    },

    /// A problem with [per-tenant MySQL users](crate::tenant_users): the settings are invalid or
    /// used without MySQL, the backstop is off without them, a tenant has no user yet, or its
    /// password can't be decrypted.
    #[error("MySQL tenant users: {reason}")]
    MySqlTenantUsers {
        /// What's wrong.
        reason: String,
    },

    /// A problem with [per-tenant PostgreSQL roles](crate::postgres_roles): the server is older
    /// than PostgreSQL 16, the template's role lacks `CREATEROLE`, a tenant has no role yet, its
    /// password can't be decrypted, a role statement failed, or a tenant database isn't owned
    /// by the template's role.
    #[error("PostgreSQL tenant roles: {reason}")]
    PostgresTenantRoles {
        /// What's wrong.
        reason: String,
    },

    /// [`urls`](crate::urls) can't work out the tenant's host: its primary domain is empty, a
    /// central domain or not a host name, or no domain is configured.
    #[error("can't build a URL for tenant `{key}`: {reason}")]
    TenantUrlUnavailable {
        /// The tenant's key.
        key: String,
        /// Why.
        reason: &'static str,
    },

    /// [`urls::signed_route`](crate::urls::signed_route) was asked for a URL the framework
    /// builds on another host: outside a request on the tenant's host, only a route in a domain
    /// group can be signed for the tenant. The framework signs a URL for the host it builds it on
    /// and can't sign one for another.
    #[error(
        "can't sign a URL on tenant `{key}`'s host here: sign it in a request on that host, or put the route in a domain group"
    )]
    TenantUrlNotSignable {
        /// The tenant's key.
        key: String,
    },

    /// The tenant is in maintenance (`tenants:down`). Renders as `503`, like
    /// [`TenantNotReady`](Self::TenantNotReady), but is its own error: the tenant is provisioned,
    /// and an operator took it down on purpose.
    #[error("tenant `{key}` is down for maintenance")]
    TenantInMaintenance {
        /// The tenant's key.
        key: String,
        /// How many seconds clients should wait, if the operator said.
        retry_after: Option<u64>,
    },

    /// A tenant storage path would leave the tenant's directory: empty, absolute, with an empty,
    /// `.` or `..` segment, a backslash or a control character.
    #[error("`{path}` isn't a path inside the tenant's storage")]
    OutsideTenantStorage {
        /// The path, truncated to 200 characters.
        path: String,
    },

    /// A [`TenantDisk`](crate::storage::TenantDisk) was used in another tenant's scope, or one
    /// made from the current scope was used outside it. Also a copy or move from one tenant's disk
    /// to another tenant's, where `current` is the tenant the file belongs to.
    #[error("tenant `{disk}`'s storage was used {}", match current { Some(key) => format!("in tenant `{key}`'s scope"), None => "outside its scope".to_owned() })]
    TenantStorageMismatch {
        /// The tenant the disk is for.
        disk: String,
        /// The tenant in scope, if any.
        current: Option<String>,
    },

    /// A disk in [`TenancyConfig::tenant_disks`](crate::TenancyConfig::tenant_disks) was asked for
    /// without looking up the tenant's own, which would have used the shared one.
    #[error(
        "tenants can have their own `{disk}` disk, which takes a lookup: open it with `storage::open(\"{disk}\").await`, or `TenantDisk::open` in central code"
    )]
    TenantDiskNeedsLookup {
        /// The disk.
        disk: String,
    },

    /// An impersonation token was refused: unknown, tampered with, expired, already used, for
    /// another tenant or guard, consumed on a central domain, or its user isn't the tenant's.
    /// The response says no more than that; the reason is logged. Renders as `403`.
    #[error("this impersonation link isn't valid")]
    ImpersonationRefused {
        /// Why, for logs.
        reason: &'static str,
    },

    /// [`Impersonation::create`](crate::impersonation::Impersonation::create) was called inside
    /// a tenant scope. Tokens are created by central code only, so one tenant's code doesn't mint
    /// a link into another tenant by mistake. It's a guard against mistakes, not a boundary:
    /// code that calls `tenancy::central` first isn't in a tenant scope. Renders as `500`: it's a
    /// mistake in the application.
    #[error(
        "impersonation tokens are created by central code only; this call ran inside tenant `{scope}`'s scope"
    )]
    ImpersonationInTenantScope {
        /// The tenant whose scope the call ran in.
        scope: String,
    },

    /// An impersonation's redirect path isn't a path on the tenant's own host: it must start
    /// with one `/`, and carry no scheme, host, backslash or control character.
    #[error("`{path}` isn't a relative path on the tenant's host")]
    InvalidRedirectPath {
        /// The path, truncated to 200 characters.
        path: String,
    },

    /// A tenant operation would have dropped or provisioned the central or template
    /// connection's database.
    #[error("refusing to touch `{database}`: it's the central or template connection's database")]
    ProtectedDatabase {
        /// The database.
        database: String,
    },

    /// [`Tenants::provision`](crate::Tenants::provision) creates a new tenant's database, and it
    /// already exists: a tenant before this one used the key and its database wasn't dropped, or
    /// a concurrent call created it first. The existing database is left alone. Renders as `409`.
    #[error(
        "tenant database `{database}` already exists; provisioning a new tenant never adopts an existing database"
    )]
    DatabaseExists {
        /// The database.
        database: String,
    },

    /// A [tenant database server](crate::servers) can't be registered or used as asked: outside
    /// database-per-tenant mode, on SQLite, of another driver than the template's, an account
    /// the server can't hold, a server still in use. The reason says which.
    #[error("tenant database servers: {reason}")]
    DatabaseServers {
        /// What's wrong.
        reason: String,
    },

    /// [`max_open_tenants`](crate::TenancyConfig::max_open_tenants) tenants are in use in this
    /// process, and none finished within
    /// [`open_tenants_wait`](crate::TenancyConfig::open_tenants_wait). Nothing was connected.
    #[error(
        "{limit} tenants are in use in this process, the most `max_open_tenants` allows, and none \
         finished in time"
    )]
    TenantConnectionsBusy {
        /// The limit.
        limit: usize,
    },

    /// The name a tenant gives its database
    /// ([`Tenant::database_name`](crate::Tenant::database_name)) can't be used. The tenant isn't
    /// served or provisioned under another name.
    #[error("tenant `{key}` can't name its database `{name}`: {reason}")]
    TenantDatabaseName {
        /// The tenant's key.
        key: String,
        /// The name it gave.
        name: String,
        /// Why it's refused.
        reason: String,
    },

    /// A tenant names a database server ([`Tenant::database_server`](crate::Tenant::database_server))
    /// that the registry doesn't hold. Fails closed: the tenant isn't served or provisioned
    /// anywhere. Register the server with `tenants:server-add`, or correct the tenant's row.
    #[error("the database server `{server}` isn't registered; run `tenants:server-add` for it")]
    ServerNotApproved {
        /// The name the tenant gave.
        server: String,
    },

    /// A registered database server's fingerprint isn't one accepted for it, or is the central or
    /// template connection's server's. Checked when its connections are set up and on the
    /// revalidation interval.
    #[error("the database server `{server}` was refused: {reason}")]
    ServerFingerprintMismatch {
        /// The server's registered name.
        server: String,
        /// What it reported, and what to do.
        reason: String,
    },

    /// A lifecycle event's database identity is no longer the tenant's
    /// ([`lifecycle::as_tenant`](crate::lifecycle::as_tenant)): the tenant was deprovisioned, and
    /// perhaps provisioned again under the same key, after the event was dispatched. The
    /// listener's work isn't run, so it never reaches the new database. Renders as `409`.
    #[error("tenant `{key}`'s database is no longer the one the event was about")]
    StaleLifecycleEvent {
        /// The tenant's key.
        key: String,
    },

    /// Pending tenant databases ([`pending`](crate::pending)) can't be used as configured, or a
    /// pending-database command or claim was refused: MySQL tenants, single-database mode,
    /// clashing prefixes, a tenant migration that needs a tenant, a tenant with an identity
    /// already stored. The reason says which, and what to do.
    #[error("pending tenant databases: {reason}")]
    PendingDatabases {
        /// What's wrong.
        reason: String,
    },

    /// [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) found the tenant's
    /// database already marked ready, and wasn't told to adopt a ready database. Renders as
    /// `409`.
    #[error(
        "tenant database `{database}` is already provisioned; pass `IfReady::Migrate` to migrate a ready tenant"
    )]
    AlreadyProvisioned {
        /// The database.
        database: String,
    },

    /// [`InitializeTenancyFromOrigin`](crate::middleware::InitializeTenancyFromOrigin) found the
    /// request's `Origin` and `Host` naming different tenants, and the route group doesn't allow
    /// it. Renders as `403`.
    #[error("the request's Origin names tenant `{origin}` but its Host names tenant `{host}`")]
    OriginHostMismatch {
        /// The tenant the `Origin` names.
        origin: String,
        /// The tenant the `Host` names.
        host: String,
    },

    /// The tenant's stored database identity isn't the one this run expected: another
    /// provisioning run, `tenants:record-identity` or a deprovisioning changed it first, and the
    /// compare-and-set ([`TenantFinder::store_database_identity`]) wrote nothing; or the row,
    /// loaded again after a write, doesn't hold what was written (another run changed it since,
    /// or the finder didn't store it). The run leaves nothing of its own behind: a database it
    /// had created is dropped again, and a run that was dropping one drops nothing. Load the
    /// tenant again and retry: a retry continues the database the other run created, when its
    /// marker carries the identity now stored. Renders as `409`.
    ///
    /// [`TenantFinder::store_database_identity`]: crate::resolvers::TenantFinder::store_database_identity
    #[error(
        "tenant `{key}`'s stored database identity isn't the one this run expected: another run changed it (a concurrent provisioning or deprovisioning, or `tenants:record-identity`), or the finder's `store_database_identity` didn't store it. This run left nothing of its own behind. Load the tenant again and retry"
    )]
    IdentityConflict {
        /// The tenant's key.
        key: String,
    },

    /// On MySQL, the central connection names no database, so the package can't tell the
    /// central database from a tenant's, and won't create, migrate or drop a tenant database.
    /// Name the database in the central connection's URL.
    #[error(
        "the central connection `{connection}` names no database, so tenant databases can't be told apart from it; name the database in its URL"
    )]
    CentralDatabaseUnknown {
        /// The central connection.
        connection: String,
    },

    /// [`TenantDomain::attach`](crate::default_tenant::TenantDomain::attach) was given a host
    /// that can't belong to a tenant: empty, or one of the
    /// [central domains](crate::TenancyConfig::central_domains).
    #[error("`{domain}` can't be a tenant's domain: {reason}")]
    DomainNotAllowed {
        /// The host, normalised.
        domain: String,
        /// Why.
        reason: &'static str,
    },

    /// [`TenantDomain::make_primary`](crate::default_tenant::TenantDomain::make_primary) was
    /// given a domain that isn't attached to the tenant: attach it first.
    #[error("`{domain}` isn't one of tenant `{key}`'s domains")]
    DomainNotAttached {
        /// The host, normalised.
        domain: String,
        /// The tenant's key.
        key: String,
    },

    /// A resource-syncing function ([`syncing`](crate::syncing)) was called inside a tenant scope.
    /// They choose their tenants themselves, so tenant code can't write into other tenants by
    /// mistake. Renders as `500`: it's a mistake in the application.
    #[error(
        "resource syncing runs from central code only; this call ran inside tenant `{scope}`'s scope"
    )]
    SyncInTenantScope {
        /// The tenant whose scope the call ran in.
        scope: String,
    },

    /// A scheduled-deletion function ([`deletion`](crate::deletion)) was called inside a tenant
    /// scope. Deletions are scheduled, cancelled and carried out from central code only, so
    /// tenant code can't delete another tenant, or itself. Renders as `500`: it's a mistake in the
    /// application.
    #[error(
        "scheduled deletion runs from central code only; this call ran inside tenant `{scope}`'s scope"
    )]
    DeletionInTenantScope {
        /// The tenant whose scope the call ran in.
        scope: String,
    },

    /// A run of `tenants:delete-due` has claimed this tenant's deletion, so it can no longer be
    /// cancelled or rescheduled. A claim that doesn't finish is tried again after
    /// [`CLAIM_TIMEOUT`](crate::deletion::CLAIM_TIMEOUT).
    #[error("tenant `{key}` is being deleted; its deletion can't be cancelled or rescheduled now")]
    DeletionInProgress {
        /// The tenant's key.
        key: String,
    },

    /// A synced resource has no central row with this global id, so there's nothing to copy.
    #[error("synced resource `{resource}` has no central row `{global_id}`")]
    SyncedResourceNotFound {
        /// The resource's name.
        resource: String,
        /// The global id looked for.
        global_id: String,
    },

    /// A tenant setting's name or value was refused: see [`settings`](crate::settings).
    #[error("tenant setting `{name}` refused: {reason}")]
    InvalidSetting {
        /// The setting's name.
        name: String,
        /// Why.
        reason: &'static str,
    },

    /// The tenant directory doesn't know this tenant.
    #[error("no such tenant `{key}`")]
    NoSuchTenant {
        /// The key looked for.
        key: String,
    },

    /// Tenant migrations waited
    /// [`migration_lock_timeout`](crate::TenancyConfig::migration_lock_timeout) for the tenant's
    /// migration lock and didn't get it: another migration of the tenant is still running, or
    /// another session holds the lock, which `blocking` names when the server says. Nothing was
    /// migrated; run it again. Every driver since 0.1.0-beta.7; MySQL only before.
    #[error(
        "timed out after {seconds}s waiting for the tenant migration lock of `{database}`, held by {blocking}: another migration of this tenant is running, or another session holds the lock; nothing was migrated"
    )]
    MigrationLockTimeout {
        /// The tenant database.
        database: String,
        /// How long it waited, in seconds.
        seconds: u64,
        /// The session holding the lock, as far as the server said (0.1.0-beta.7).
        blocking: String,
    },

    /// On a tenant connection, a statement that reaches, or may reach, outside the tenant's own
    /// database (MySQL, SQLite), or manages the database server (PostgreSQL), was refused. In
    /// single-database mode, inside a tenant's scope: a server-wide statement (PostgreSQL), `USE`
    /// or a database statement (MySQL), or `ATTACH` or `DETACH` (SQLite). This is a backstop, not a boundary:
    /// see the database pages of the documentation.
    #[error("refused on tenant connection `{connection}`: {reason}")]
    OutsideTenantDatabase {
        /// The tenant connection.
        connection: String,
        /// Why.
        reason: &'static str,
    },

    /// A PostgreSQL-only operation was given a connection to another database.
    #[error("connection `{connection}` isn't PostgreSQL; {operation} needs PostgreSQL")]
    NotPostgres {
        /// The connection's name.
        connection: String,
        /// What needed PostgreSQL.
        operation: &'static str,
    },
}

impl TenancyError {
    /// The HTTP status the error renders with.
    ///
    /// ```
    /// use laravel_rust_tenancy::TenancyError;
    ///
    /// assert_eq!(TenancyError::NoTenant.status(), 500);
    /// ```
    #[must_use]
    #[allow(clippy::too_many_lines, reason = "one arm for each status")]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::SessionTenantMismatch
            | Self::UserTenantMismatch
            | Self::SignedUrlTenantMismatch
            | Self::ImpersonationRefused { .. }
            | Self::OriginHostMismatch { .. }
            | Self::InvalidSignature => StatusCode::FORBIDDEN,
            Self::TenantConnectionsBusy { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::TenantNotReady { .. } | Self::TenantInMaintenance { .. } => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::DatabaseExists { .. }
            | Self::AlreadyProvisioned { .. }
            | Self::DeletionInProgress { .. }
            | Self::StaleLifecycleEvent { .. }
            | Self::IdentityConflict { .. } => StatusCode::CONFLICT,
            Self::DomainNotAllowed { .. }
            | Self::DomainNotAttached { .. }
            | Self::InvalidSetting { .. }
            | Self::InvalidRedirectPath { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::AmbiguousHost { .. }
            | Self::AmbiguousTenantParameter { .. }
            | Self::AmbiguousTenantCookie { .. } => StatusCode::BAD_REQUEST,
            Self::InvalidKey { .. }
            | Self::ReservedKey { .. }
            | Self::SyncedResourceNotFound { .. }
            | Self::NoSuchTenant { .. }
            | Self::TenantNotFound
            | Self::WrongDomain
            | Self::WrongTenant
            | Self::TenantRowNotFound => StatusCode::NOT_FOUND,
            Self::NoTenant
            | Self::TenantsFailed { .. }
            | Self::WrongTenantType { .. }
            | Self::NoCentralDomains
            | Self::NotConfigured
            | Self::CentralConnectionsUnset { .. }
            | Self::SharedDefaultCacheStore { .. }
            | Self::UnboundStatefulApi { .. }
            | Self::SignedUrlParameterReserved
            | Self::PendingDatabases { .. }
            | Self::DatabaseServers { .. }
            | Self::TenantDatabaseName { .. }
            | Self::ServerNotApproved { .. }
            | Self::ServerFingerprintMismatch { .. }
            | Self::RequiresDatabaseMode { .. }
            | Self::TestDatabaseExists { .. }
            | Self::TenantConnectionOutsideScope { .. }
            | Self::SignedUrlTenantIgnored
            | Self::EmptyCachePrefix { .. }
            | Self::InvalidDatabasePrefix { .. }
            | Self::DatabaseNameTooLong { .. }
            | Self::OutsidePrefix { .. }
            | Self::InvalidDatabaseName { .. }
            | Self::UnsupportedTemplate { .. }
            | Self::ConnectionNameTaken { .. }
            | Self::NotEnumerable
            | Self::NoTenancyDecision
            | Self::SessionStartedAfterBinding
            | Self::SessionStartedBeforeTenancy
            | Self::TenantSessions { .. }
            | Self::TenantTableOnCentral { .. }
            | Self::UnscopedQuery { .. }
            | Self::UnscopedConnection { .. }
            | Self::OutsideTenantDatabase { .. }
            | Self::MigrationLockTimeout { .. }
            | Self::CentralDatabaseUnknown { .. }
            | Self::ScopeConnectionMismatch { .. }
            | Self::TenantConnectionWithoutTenant { .. }
            | Self::UncheckedTenantWrite { .. }
            | Self::TenantFlush
            | Self::LockOwnerInAnotherTenant { .. }
            | Self::UnsegmentedResumeFromTenant
            | Self::ConnectionNameConflict { .. }
            | Self::EmptyDatabasePrefix
            | Self::TenantIsCentral { .. }
            | Self::DatabaseMismatch { .. }
            | Self::ChunkOutOfOrder { .. }
            | Self::FinderReturnedOtherTenant { .. }
            | Self::ImpersonationInTenantScope { .. }
            | Self::SyncInTenantScope { .. }
            | Self::DeletionInTenantScope { .. }
            | Self::NotPostgres { .. }
            | Self::WrongDriver { .. }
            | Self::MixedDrivers { .. }
            | Self::DriverNotEnabled { .. }
            | Self::UnsupportedDriver { .. }
            | Self::SqliteDirectory { .. }
            | Self::OutsideDirectory { .. }
            | Self::PartiallyApplied { .. }
            | Self::DatabaseIdentityMismatch { .. }
            | Self::DatabaseIdentityRequired { .. }
            | Self::RowLevelSecurity { .. }
            | Self::TenantSchema { .. }
            | Self::DatabaseNotOwned { .. }
            | Self::OutsideTenantStorage { .. }
            | Self::MySqlTenantUsers { .. }
            | Self::PostgresTenantRoles { .. }
            | Self::TenantUrlUnavailable { .. }
            | Self::TenantUrlNotSignable { .. }
            | Self::WorkflowStoreNotTenantAware { .. }
            | Self::WorkflowScopeLost
            | Self::WorkflowWithoutScope
            | Self::ReservedWorkflowAttribute { .. }
            | Self::WorkflowAttributeTooLong { .. }
            | Self::CentralWorkflowLinkInTenant
            | Self::TenantStorageMismatch { .. }
            | Self::TenantDiskNeedsLookup { .. }
            | Self::ProtectedDatabase { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Wrap the error in a [`laravel::Error`] with its [`status`](Self::status).
    ///
    /// ```
    /// use laravel_rust_tenancy::TenancyError;
    ///
    /// let error = TenancyError::NoTenant.into_error();
    ///
    /// assert_eq!(error.status(), 500);
    /// assert!(error.is::<TenancyError>());
    /// ```
    #[track_caller]
    pub fn into_error(self) -> laravel::Error {
        laravel::Error::new(self.status(), self)
    }
}

/// The message of [`TenancyError::DatabaseNotOwned`].
fn not_owned_message(
    key: &str,
    database: &str,
    operation: &str,
    stored: Option<&str>,
    marker: Option<&str>,
    found: Option<&str>,
) -> String {
    let stored = stored.map_or_else(
        || "no identity is stored for the tenant".to_owned(),
        |stored| format!("the identity stored for the tenant is `{stored}`"),
    );
    let found = match (marker, found) {
        (None, _) => "the database has no marker".to_owned(),
        (Some(status), Some(found)) => {
            format!("its marker says `{status}` and carries the identity `{found}`")
        }
        (Some(status), None) => format!("its marker says `{status}` and carries no identity"),
    };
    format!(
        "{operation}: refusing to touch `{database}` for tenant `{key}`: {stored}, and {found}. It isn't shown to be this tenant's database (on a registered server, check the server the tenant's row names), so nothing was dropped, cleared or read. Check the database by hand"
    )
}

/// The message of [`TenancyError::DatabaseIdentityMismatch`].
fn identity_message(key: &str, database: &str, recorded: bool) -> String {
    if recorded {
        format!(
            "tenant `{key}`'s database `{database}` doesn't carry the identity stored for the tenant; refusing to use another tenant's database"
        )
    } else {
        format!(
            "tenant `{key}` has no database identity recorded, but a database `{database}` already exists under its name, so it's refused: a tenant with no identity recorded never continues an existing database, whatever its marker says. If it's this tenant's own ready database (from before identities were recorded, as after upgrading to 0.1.0-beta.4), record it with `tenants:record-identity --tenant={key}`. Otherwise (an earlier tenant with this key left it behind), check its data, then drop it by hand as the server's admin account: `tenants:drop-database` refuses a database it can't show is the tenant's"
        )
    }
}
