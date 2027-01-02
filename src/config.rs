use std::num::NonZeroUsize;
use std::path::PathBuf;

use crate::{TenancyError, TenantKey};

/// The `tenancy` configuration section.
///
/// [`TenancyServiceProvider`](crate::TenancyServiceProvider) sets the defaults. Change them in
/// the application's config, which runs after the provider's:
///
/// ```no_run
/// use laravel::Application;
/// use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyServiceProvider};
///
/// let app = Application::configure()
///     .with_providers(|providers| {
///         providers.add(TenancyServiceProvider);
///     })
///     .with_config(|config, _env| {
///         let tenancy = config.section_mut::<TenancyConfig>();
///         tenancy.mode = Mode::Database;
///         tenancy.central_domains = vec!["example.com".into()];
///     })
///     .create();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent settings an application turns on or off, not a state machine"
)]
pub struct TenancyConfig {
    /// How tenants are isolated. The default is [`Mode::Database`].
    pub mode: Mode,
    /// Hosts that serve the central application rather than a tenant, such as `example.com`.
    pub central_domains: Vec<String>,
    /// The connection that holds central data, such as the tenants table, sessions and jobs.
    /// `None`, the default, uses the application's default connection.
    pub central_connection: Option<String>,
    /// In database-per-tenant mode, the connection that tenant connections copy, with the
    /// database name swapped. The default is `tenant_template`.
    pub template_connection: String,
    /// In database-per-tenant mode, the prefix of every tenant database's name: tenant `acme`
    /// uses database `tenant_acme`. The default is `tenant_`.
    ///
    /// [`PostgresDatabaseManager::from_config`](crate::database::PostgresDatabaseManager::from_config)
    /// also refuses to create or drop any database whose name doesn't start with it.
    pub database_prefix: String,
    /// In database-per-tenant mode, whether a tenant's connection is checked on first
    /// registration: the package connects once and fails with
    /// [`TenancyError::DatabaseMismatch`] unless the server reports the tenant's database. The
    /// default is `true`. Turning it off doesn't turn off the readiness check
    /// ([`check_tenant_readiness`](Self::check_tenant_readiness)); turn both off only in tests
    /// that register connections without a server.
    pub verify_tenant_database: bool,
    /// In database-per-tenant mode, whether a tenant's connection is registered for a request
    /// only when its database exists and its provisioning marker says ready (otherwise
    /// [`TenancyError::TenantNotReady`]), and checked again on
    /// [`readiness_revalidate_interval`](Self::readiness_revalidate_interval). It needs a
    /// connection to the tenant's database. The default is `true`, independent of
    /// [`verify_tenant_database`](Self::verify_tenant_database). Turn it off only in tests that
    /// register connections without a server.
    pub check_tenant_readiness: bool,
    /// In database-per-tenant mode on SQLite, the directory that holds tenant databases: tenant
    /// `acme` is the file `tenant_acme.sqlite` in it. It must be an absolute path to an existing
    /// directory; the application refuses to boot otherwise. Every file the package creates,
    /// opens or deletes is checked to resolve inside it, symlinks included. Not used by other
    /// drivers. The default is `None`.
    pub sqlite_directory: Option<PathBuf>,
    /// Tables that exist only in tenant databases, in addition to the tables of models declared
    /// with `tenant_model!` or `belongs_to_tenant!`. List tables reached only through raw SQL
    /// here. See [`central_table_rule`](Self::central_table_rule).
    pub tenant_tables: Vec<String>,
    /// Tenant tables whose name also exists in the central database on purpose, such as
    /// `users`. [`CentralTableRule::Always`] doesn't refuse them on the central connection.
    /// [`CentralTableRule::WhileInTenantScope`] ignores this list: inside a tenant scope, reach a
    /// central table through [`tenancy::central`](crate::tenancy::central).
    pub shared_tables: Vec<String>,
    /// In database-per-tenant mode, when a query on the central connection that names a tenant
    /// table is refused. The default is [`CentralTableRule::WhileInTenantScope`].
    pub central_table_rule: CentralTableRule,
    /// In database-per-tenant mode, the connection code outside every scope is left on, whose
    /// queries are refused with [`TenancyError::UnscopedQuery`]. `None`, the default, refuses
    /// nothing: code with no scope, such as a job without
    /// [`TenantAware`](crate::jobs::TenantAware), then queries the central database.
    ///
    /// Set it with [`refuse_unscoped_queries`](Self::refuse_unscoped_queries), which also makes
    /// it the application's default connection. The application refuses to boot
    /// ([`TenancyError::UnscopedConnection`]) unless it is the default, and isn't the central
    /// or the template connection.
    pub unscoped_connection: Option<String>,
    /// In single-database mode, the column that holds the tenant key. The default is
    /// `tenant_id`.
    pub tenant_column: String,
    /// The most tenant connections kept registered at once. The default is 100.
    pub connection_cache_size: NonZeroUsize,
    /// The most tenants whose connection pools this process keeps open at once, in use or idle.
    /// `None`, the default, sets no limit beyond
    /// [`connection_cache_size`](Self::connection_cache_size), which counts idle ones only.
    ///
    /// At the limit, a tenant that isn't connected takes the place of the one idle longest. When
    /// every tenant connected is in use, it waits for up to
    /// [`open_tenants_wait`](Self::open_tenants_wait), then fails with
    /// [`TenancyError::TenantConnectionsBusy`](crate::TenancyError::TenantConnectionsBusy) (`503`).
    /// Each pool opens up to the template connection's `max_connections`, so a process holds at
    /// most this many times that, and the central connection's own. A tenant entered inside another's
    /// scope needs a place of its own, so a limit of `1` refuses nested scopes.
    pub max_open_tenants: Option<NonZeroUsize>,
    /// How long entering a tenant waits for a place when
    /// [`max_open_tenants`](Self::max_open_tenants) tenants are in use. The default is 5 seconds.
    pub open_tenants_wait: std::time::Duration,
    /// In single-database mode on PostgreSQL, have the server keep each tenant to its own rows
    /// with row-level security: see [`rls`](crate::rls) for what to do first, and what it doesn't
    /// cover. Off by default.
    ///
    /// Each tenant then has a connection pool of its own, kept as
    /// [`connection_cache_size`](Self::connection_cache_size) and
    /// [`max_open_tenants`](Self::max_open_tenants) say. Set the latter: every pool counts towards
    /// the server's `max_connections`.
    pub row_level_security: bool,
    /// With [`row_level_security`](Self::row_level_security), the connection that tenants'
    /// connections are copies of: one to the same database that logs in as a role policies apply
    /// to. The default, `None`, is the application's default connection. Name another to let
    /// central code log in as a role with `BYPASSRLS`, or to give tenants smaller pools.
    pub row_connection: Option<String>,
    /// Refuse a tenant that doesn't store its database's identity
    /// ([`Tenant::database_identity`](crate::Tenant::database_identity) is
    /// [`StoredIdentity::Untracked`](crate::StoredIdentity::Untracked)), with
    /// [`TenancyError::DatabaseIdentityRequired`](crate::TenancyError::DatabaseIdentityRequired):
    /// it isn't served, and no database is made for it. Off by default: such a tenant is then
    /// served whatever database has its name, with a warning in the log. Turn it on in
    /// database-per-tenant mode, so a tenant type of your own can't be left without the record.
    pub require_database_identity: bool,
    /// What a request for an unknown tenant gets. The default is [`Unresolved::NotFound`].
    pub unresolved: Unresolved,
    /// The status a request gets for a tenant whose row exists but whose database isn't
    /// provisioned yet ([`TenancyError::TenantNotReady`]). The default is `503 Service
    /// Unavailable`. See [`Tenants::provision`](crate::Tenants::provision).
    pub not_ready_status: laravel::http::StatusCode,
    /// Cache drivers the application registered that keep tenants' keys apart, such as its own
    /// driver that returns a [`TenantStore`](crate::cache::TenantStore). The package's own
    /// `tenancy-memory`, `tenancy-database` and `tenancy-redis` drivers always count. Read by
    /// the default-cache boot check.
    pub tenant_cache_drivers: Vec<String>,
    /// Keep each tenant's sessions in its own database, in database-per-tenant mode, with the
    /// framework's `database` session driver and no `session.connection`. Off by default: the
    /// application then refuses to boot until database sessions name the central connection.
    ///
    /// The session must start after the tenant is known, so
    /// [`InitializeTenancy`](crate::middleware::InitializeTenancy) goes at the start of the `web`
    /// group, with [`Unresolved::Central`] for central pages, whose sessions stay in the central
    /// database. A session that started before the tenant was known is refused with
    /// [`TenancyError::SessionStartedBeforeTenancy`](crate::TenancyError::SessionStartedBeforeTenancy).
    /// Each tenant's database, and the central one, needs the sessions table.
    pub sessions_in_tenant_database: bool,
    /// Lets the application boot, in either mode, with a default cache store that doesn't keep
    /// tenants' keys apart. The default is `false`: the application refuses to boot with
    /// [`TenancyError::SharedDefaultCacheStore`](crate::TenancyError::SharedDefaultCacheStore),
    /// because framework features that cache through the default store would be shared between
    /// tenants: login throttling (a successful login on one tenant resets another's count),
    /// isolated commands' locks, password resets, rate limiting and `remember`. With it set, the
    /// application logs a warning at boot and `tenants:run` warns before an isolated command.
    /// Set it only when nothing tenant-specific uses the default store.
    pub allow_shared_default_cache: bool,
    /// Lets the application boot with `stateful_api()` on and `api` routes that don't bind their
    /// session to the tenant. The default is `false`: the application refuses to boot with
    /// [`TenancyError::UnboundStatefulApi`](crate::TenancyError::UnboundStatefulApi), because a
    /// session of one tenant would be accepted on another's API. In database-per-tenant mode it
    /// signs in the user with the same ID there, if neither has a password. Set it only when
    /// every such route refuses other tenants' sessions in some other way.
    pub allow_unbound_stateful_api: bool,
    /// In database-per-tenant mode, how long a registered tenant connection is trusted before
    /// the package checks again, at the next scope entry, that its database is still the one it
    /// registered: still ready, with the same identity in its marker. A query that fails on the
    /// connection also makes the next entry check. On SQLite the file's path and inode are also
    /// checked on every entry. The default is 30 seconds. See
    /// [`provisioning`](crate::provisioning).
    pub readiness_revalidate_interval: std::time::Duration,
    /// How long tenant migrations wait for a tenant's migration lock before failing with
    /// [`TenancyError::MigrationLockTimeout`], which names the session holding it when the
    /// server says; and, with per-tenant database accounts
    /// ([`tenant_database_users`](Self::tenant_database_users)), how long creating, rotating,
    /// discarding or dropping a tenant's account waits for that tenant's lock. Every driver
    /// (0.1.0-beta.7; MySQL only before). The default is 30 seconds.
    pub migration_lock_timeout: std::time::Duration,
    /// Keys that never name a tenant: names a subdomain or a database shouldn't take, such as
    /// `www` or `admin`. [`TenantKey::parse`](crate::TenantKey::parse) refuses them with
    /// [`TenancyError::ReservedKey`] inside the application, so they never resolve as tenants,
    /// can't be entered, and can't be provisioned. The default is `www`, `api`, `admin`, `app`,
    /// `mail`, `ftp`, `static`, `assets`, `cdn`, `status`, `docs` and `central`. Each entry is
    /// compared with the key exactly; keys are lower case.
    pub reserved_keys: Vec<String>,
    /// Where resolvers and central-domain checks read the request's host. The default is
    /// [`HostSource::Host`]: the `Host` header, whatever proxy is trusted. See
    /// [`resolvers::request_host`](crate::resolvers::request_host).
    pub host_source: HostSource,
    /// The directory every tenant's files go under on a disk, as
    /// `{storage_prefix}/{tenant key}/`: see [`storage`](crate::storage). The default is
    /// `tenants`; an empty value puts each tenant's directory at the disk's root.
    pub storage_prefix: String,
    /// Disks whose tenant directory [`Tenants::deprovision`](crate::Tenants::deprovision) (and
    /// `tenants:drop-database`) deletes after dropping the database. Empty by default: files are
    /// kept.
    pub delete_storage_on_deprovision: Vec<String>,
    /// Disks that a tenant can have of its own, such as a bucket in its own account, each with
    /// the function that finds a tenant's. Open one with [`storage::open`](crate::storage::open).
    /// Empty by default. See [`TenantDisks`](crate::storage::TenantDisks).
    pub tenant_disks: crate::storage::TenantDisks,
    /// Finds the Reverb application of a tenant that has its own, for
    /// [`broadcast::event`](crate::broadcast::event) and
    /// [`AuthorizeTenantChannels`](crate::broadcast::AuthorizeTenantChannels). The default,
    /// `None`, is one application for every tenant. See
    /// [`TenantReverb`](crate::broadcast::TenantReverb).
    pub tenant_reverb: Option<crate::broadcast::TenantReverb>,
    /// Make the framework's `migrate:fresh` drop every tenant's database, and every pending one,
    /// before it drops the central tables, in database-per-tenant mode. Off by default: it then
    /// drops the central tables only, and leaves the tenants' databases behind. See
    /// [`MigrateFresh`](crate::commands::MigrateFresh).
    pub migrate_fresh_drops_tenants: bool,
    /// The scheme of tenant URLs built outside a request by [`urls`](crate::urls): `http` or
    /// `https`. `None` (the default) uses `APP_URL`'s.
    pub tenant_url_scheme: Option<String>,
    /// The domain tenants are subdomains of, for [`urls`](crate::urls), such as `example.com`
    /// (with a port if needed). `None` (the default) uses `APP_URL`'s host and port.
    pub tenant_url_domain: Option<String>,
    /// The earlier name of [`tenant_database_users`](Self::tenant_database_users), from when
    /// per-tenant accounts were MySQL only. Either one turns them on, but this one only on MySQL:
    /// with PostgreSQL or SQLite tenant connections the application refuses to boot with it on.
    #[deprecated(
        since = "0.2.0-beta.4",
        note = "use `tenant_database_users`, which covers MySQL and PostgreSQL"
    )]
    pub mysql_tenant_users: bool,
    /// In database-per-tenant mode, give each tenant its own database account and connect
    /// tenants as it. Off by default; nothing changes until it's turned on.
    ///
    /// - On MySQL: a MySQL user per tenant database, granted that database only: see
    ///   [`tenant_users`](crate::tenant_users). Needs the central connection's user to have
    ///   `CREATE USER` and `GRANT OPTION` on the tenant databases.
    /// - On PostgreSQL 16 or later: a `NOLOGIN` group role per tenant holding the tenant's
    ///   privileges, and two login roles in it that rotation alternates between: see
    ///   [`postgres_roles`](crate::postgres_roles). The template connection's role becomes the
    ///   admin account: it needs `CREATEDB` and `CREATEROLE`, and must not be a superuser for
    ///   anything but setup. Tenant migrations run as it, seeders and requests as the tenant's
    ///   role. The application refuses to boot on an older server or without `CREATEROLE`.
    ///
    /// Not available on SQLite, which has no accounts.
    pub tenant_database_users: bool,
    /// Not available in this release: the application refuses to boot with it on. Tenant
    /// roles are never granted `TEMPORARY`, because a temporary object can shadow what a
    /// `SECURITY DEFINER` routine owned by the admin account looks up. Temporary tables are
    /// planned with a per-tenant owner role, which takes the admin account out of what tenant
    /// migrations make.
    #[doc(hidden)]
    pub tenant_temporary_tables: bool,
    /// The host part of tenants' MySQL accounts, such as `%`, `10.0.%` or `localhost`. The
    /// default is `%`.
    pub mysql_tenant_user_host: String,
    /// The start of tenants' account names, followed by 12 random letters and digits: lowercase
    /// letters, digits or `_`. The default is `tnt_`. On MySQL it starts each tenant's user
    /// name, and may be 1 to 20 characters. On PostgreSQL it starts each tenant's role names,
    /// and may be 1 to 18 characters, since the login roles add `_1` or `_2`.
    pub tenant_user_prefix: String,
    /// How a tenant role's password is given to a PostgreSQL server, with
    /// [`tenant_database_users`](Self::tenant_database_users) on: wherever the package sets one
    /// (provisioning, `tenants:db-users`, `--rotate`, `--repair`, and on
    /// [registered servers](crate::servers)). [`TenantUserPasswords::Scram`], the default,
    /// sends a SCRAM-SHA-256 verifier computed by the package. Use
    /// [`TenantUserPasswords::Plaintext`] on servers that refuse verifiers, such as Laravel
    /// Cloud's Serverless Postgres (Neon). Not used on MySQL, where the server generates each
    /// password.
    pub tenant_user_passwords: TenantUserPasswords,
    /// What a PostgreSQL proxy needs at the end of every login name to route it, such as
    /// `PlanetScale`'s `.` and branch ID, or Supabase's pooler's `.` and project reference. Each
    /// tenant's role keeps its own name on the server, and its connections log in as that name
    /// with this added. The default is empty.
    ///
    /// It needs [`tenant_database_users`](Self::tenant_database_users) on PostgreSQL, and the
    /// template connection's user name must end with it; the application refuses to boot
    /// otherwise. It applies to the template connection's server, not to
    /// [registered servers](crate::servers).
    pub postgres_login_suffix: String,
    /// Schemas in the central PostgreSQL database that hold extensions, such as `extensions`. A
    /// tenant with a schema ([`Isolation::Schema`](crate::Isolation::Schema)) finds their types and
    /// functions without naming the schema, after its own and never in `public`, where the central
    /// tables usually are. The default is empty. The application refuses to boot with `public` or a
    /// name under [`database_prefix`](Self::database_prefix) here.
    pub postgres_extension_schemas: Vec<String>,
    /// The earlier name of [`tenant_user_prefix`](Self::tenant_user_prefix). It's used only
    /// while `tenant_user_prefix` is left at its default.
    #[deprecated(since = "0.2.0-beta.4", note = "use `tenant_user_prefix`")]
    pub mysql_tenant_user_prefix: String,
    /// Whether the SQL backstop runs on MySQL and SQLite tenant connections (refusing statements
    /// that name another database). On by default. It can be turned off only with
    /// [`tenant_database_users`](Self::tenant_database_users) on MySQL, where the server refuses
    /// other databases itself; the application refuses to boot otherwise. On PostgreSQL tenant
    /// connections the refusal of server-wide statements always runs, whatever this says: see
    /// "Running without a role per tenant" on the PostgreSQL database page.
    pub sql_backstop: bool,
    /// Read a tenant's [maintenance](crate::maintenance) state on every request and job, with
    /// one query on its connection. Off by default: each process reads it with the rest of the
    /// marker, at registration and every
    /// [`readiness_revalidate_interval`](Self::readiness_revalidate_interval), so `tenants:down`
    /// reaches other processes within that interval.
    pub check_tenant_maintenance_per_request: bool,
    /// How many pending tenant databases to keep ready: created and migrated ahead of time, so
    /// [`Tenants::provision_from_pending`](crate::Tenants::provision_from_pending) can hand one
    /// to a new tenant by renaming it. `0`, the default, turns pending databases off. PostgreSQL
    /// and SQLite only: see [`pending`](crate::pending).
    pub pending_pool_size: usize,
    /// The start of every pending database's name, followed by 24 random lowercase letters and
    /// digits. The default is `pending_`. ASCII letters, digits and `_`; neither it nor
    /// [`database_prefix`](Self::database_prefix) may start with the other, compared without
    /// case, so no tenant key can name a pending database. Checked when the pool is used.
    pub pending_database_prefix: String,
}

/// The connection [`TenancyConfig::refuse_unscoped_queries`] adds.
const UNSCOPED_CONNECTION: &str = "tenancy_unscoped";

impl TenancyConfig {
    /// Refuse every query that runs neither as a tenant nor inside
    /// [`tenancy::central`](crate::tenancy::central), in database-per-tenant mode.
    ///
    /// Without it, code that never entered a scope, such as a job that forgot
    /// [`TenantAware`](crate::jobs::TenantAware) or a route outside
    /// [`InitializeTenancy`](crate::middleware::InitializeTenancy), runs on the application's
    /// default connection: the central database. Where that has a table of the
    /// same name, such as `users`, the query succeeds against the wrong data. With it, the query
    /// fails with [`TenancyError::UnscopedQuery`].
    ///
    /// Call it last in `with_config`, with the central connection as the default. It keeps that
    /// connection as [`central_connection`](Self::central_connection) (unless one is set
    /// already), and makes a new default connection, `tenancy_unscoped`, that every query is
    /// refused on. A tenant's scope, `tenancy::central` and a connection named explicitly work
    /// as before. Afterwards:
    ///
    /// - central work in commands, scheduled tasks and jobs without `TenantAware` goes inside
    ///   `tenancy::central`, and central routes behind
    ///   [`EnsureCentral`](crate::middleware::EnsureCentral);
    /// - the framework's `migrate`, `migrate:status` and `db:seed` need `--database=` and the
    ///   central connection's name.
    ///
    /// ```
    /// use laravel::config::Config;
    /// use laravel::config::database::ConnectionConfig;
    /// use laravel_rust_tenancy::TenancyConfig;
    ///
    /// # let mut config = Config::default();
    /// # let config = &mut config;
    /// # config.set(TenancyConfig::default());
    /// config.database.add_connection("pgsql", ConnectionConfig::new("postgres://db/app"));
    /// config.database.default = "pgsql".into();
    ///
    /// TenancyConfig::refuse_unscoped_queries(config);
    ///
    /// let tenancy = config.section::<TenancyConfig>();
    /// assert_eq!(tenancy.central_connection.as_deref(), Some("pgsql"));
    /// assert_eq!(config.database.default, "tenancy_unscoped");
    /// ```
    pub fn refuse_unscoped_queries(config: &mut laravel::config::Config) {
        let central = config.database.default.clone();
        // A copy of the central connection, so its driver is the one queries are built for. It
        // never runs one.
        if let Some(connection) = config.database.connections.get(&central).cloned() {
            config
                .database
                .add_connection(UNSCOPED_CONNECTION, connection);
        }
        config.database.default = UNSCOPED_CONNECTION.into();
        let tenancy = config.section_mut::<Self>();
        tenancy.central_connection.get_or_insert(central);
        tenancy.unscoped_connection = Some(UNSCOPED_CONNECTION.into());
    }
}

/// The default [`TenancyConfig::tenant_user_prefix`].
const DEFAULT_TENANT_USER_PREFIX: &str = "tnt_";

impl TenancyConfig {
    /// The prefix tenants' account names start with:
    /// [`tenant_user_prefix`](Self::tenant_user_prefix), or the deprecated
    /// `mysql_tenant_user_prefix` while the new one is left at its default.
    #[allow(deprecated)]
    pub(crate) fn account_prefix(&self) -> &str {
        if self.tenant_user_prefix == DEFAULT_TENANT_USER_PREFIX {
            &self.mysql_tenant_user_prefix
        } else {
            &self.tenant_user_prefix
        }
    }

    /// Whether per-tenant accounts are switched on: by
    /// [`tenant_database_users`](Self::tenant_database_users), or by its deprecated MySQL-only
    /// name.
    #[allow(deprecated)]
    pub(crate) fn accounts_switched_on(&self) -> bool {
        self.tenant_database_users || self.mysql_tenant_users
    }
}

impl Default for TenancyConfig {
    /// ```
    /// use laravel_rust_tenancy::{Mode, TenancyConfig};
    ///
    /// let config = TenancyConfig::default();
    /// assert_eq!(config.mode, Mode::Database);
    /// assert_eq!(config.tenant_column, "tenant_id");
    /// assert_eq!(config.connection_cache_size.get(), 100);
    /// ```
    #[allow(deprecated)]
    fn default() -> Self {
        Self {
            mode: Mode::Database,
            central_domains: Vec::new(),
            central_connection: None,
            template_connection: "tenant_template".into(),
            database_prefix: "tenant_".into(),
            verify_tenant_database: true,
            check_tenant_readiness: true,
            sqlite_directory: None,
            tenant_tables: Vec::new(),
            shared_tables: Vec::new(),
            central_table_rule: CentralTableRule::WhileInTenantScope,
            unscoped_connection: None,
            tenant_column: "tenant_id".into(),
            connection_cache_size: NonZeroUsize::new(100).expect("100 is not zero"),
            max_open_tenants: None,
            open_tenants_wait: std::time::Duration::from_secs(5),
            row_level_security: false,
            row_connection: None,
            require_database_identity: false,
            unresolved: Unresolved::NotFound,
            not_ready_status: laravel::http::StatusCode::SERVICE_UNAVAILABLE,
            tenant_cache_drivers: Vec::new(),
            sessions_in_tenant_database: false,
            allow_shared_default_cache: false,
            allow_unbound_stateful_api: false,
            readiness_revalidate_interval: std::time::Duration::from_secs(30),
            migration_lock_timeout: std::time::Duration::from_secs(30),
            reserved_keys: [
                "www", "api", "admin", "app", "mail", "ftp", "static", "assets", "cdn", "status",
                "docs", "central",
            ]
            .map(String::from)
            .to_vec(),
            host_source: HostSource::Host,
            storage_prefix: "tenants".into(),
            delete_storage_on_deprovision: Vec::new(),
            tenant_disks: crate::storage::TenantDisks::default(),
            tenant_reverb: None,
            migrate_fresh_drops_tenants: false,
            tenant_url_scheme: None,
            tenant_url_domain: None,
            mysql_tenant_users: false,
            tenant_database_users: false,
            tenant_temporary_tables: false,
            mysql_tenant_user_host: "%".into(),
            tenant_user_prefix: DEFAULT_TENANT_USER_PREFIX.into(),
            mysql_tenant_user_prefix: DEFAULT_TENANT_USER_PREFIX.into(),
            postgres_login_suffix: String::new(),
            postgres_extension_schemas: Vec::new(),
            tenant_user_passwords: TenantUserPasswords::Scram,
            sql_backstop: true,
            check_tenant_maintenance_per_request: false,
            pending_pool_size: 0,
            pending_database_prefix: "pending_".into(),
        }
    }
}

impl TenancyConfig {
    /// Whether `host` is one of the [central domains](Self::central_domains). Both sides are
    /// compared through [`normalize_host`](crate::resolvers::normalize_host), so case, a port and
    /// a trailing dot don't matter.
    ///
    /// ```
    /// use laravel_rust_tenancy::TenancyConfig;
    ///
    /// let mut config = TenancyConfig::default();
    /// config.central_domains = vec!["example.com".into()];
    ///
    /// assert!(config.is_central_domain("Example.COM"));
    /// assert!(config.is_central_domain("example.com."));
    /// assert!(!config.is_central_domain("acme.example.com"));
    /// ```
    #[must_use]
    pub fn is_central_domain(&self, host: &str) -> bool {
        let host = crate::resolvers::normalize_host(host);
        self.central_domains
            .iter()
            .any(|domain| crate::resolvers::normalize_host(domain) == host)
    }
}

impl TenancyConfig {
    /// The longest database name PostgreSQL allows, in bytes, which is also the strictest limit
    /// of the supported drivers. [`database_name`](Self::database_name) uses it;
    /// [`database_name_for`](Self::database_name_for) uses each driver's own.
    pub const MAX_DATABASE_NAME_LEN: usize = 63;

    /// The name of `key`'s database: the [database prefix](Self::database_prefix) followed by
    /// the key, checked against PostgreSQL's limit of
    /// [`MAX_DATABASE_NAME_LEN`](Self::MAX_DATABASE_NAME_LEN) bytes. The package itself uses
    /// [`database_name_for`](Self::database_name_for) with the template connection's driver.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabasePrefix`] when the prefix isn't ASCII letters,
    /// digits and `_`, and [`TenancyError::DatabaseNameTooLong`] when the name is too long.
    ///
    /// ```
    /// use laravel_rust_tenancy::{TenancyConfig, TenantKey};
    ///
    /// let config = TenancyConfig::default();
    /// assert_eq!(config.database_name(&TenantKey::parse("acme")?)?, "tenant_acme");
    /// # Ok::<_, laravel::Error>(())
    /// ```
    pub fn database_name(&self, key: &TenantKey) -> laravel::Result<String> {
        self.checked_name(key, Self::MAX_DATABASE_NAME_LEN)
    }

    /// [`database_name`](Self::database_name) checked against `driver`'s limit: 63 bytes on
    /// PostgreSQL, 64 characters on MySQL, and 128 on SQLite, where the name becomes a file name.
    ///
    /// # Errors
    ///
    /// As [`database_name`](Self::database_name).
    ///
    /// ```
    /// use laravel::db::Driver;
    /// use laravel_rust_tenancy::{TenancyConfig, TenantKey};
    ///
    /// let mut config = TenancyConfig::default();
    /// config.database_prefix = "t".into();
    /// let key = TenantKey::parse("a".repeat(63))?;
    ///
    /// assert!(config.database_name_for(&key, Driver::MySql).is_ok());
    /// assert!(config.database_name_for(&key, Driver::Postgres).is_err());
    /// # Ok::<_, laravel::Error>(())
    /// ```
    pub fn database_name_for(
        &self,
        key: &TenantKey,
        driver: laravel::db::Driver,
    ) -> laravel::Result<String> {
        self.checked_name(key, crate::driver::max_database_name_len(driver))
    }

    fn checked_name(&self, key: &TenantKey, limit: usize) -> laravel::Result<String> {
        check_database_prefix(&self.database_prefix)?;
        let name = format!("{}{key}", self.database_prefix);
        if name.len() > limit {
            return Err(TenancyError::DatabaseNameTooLong { name, limit }.into_error());
        }

        Ok(name)
    }
}

/// Check that a database prefix is ASCII letters, digits and `_`.
pub(crate) fn check_database_prefix(prefix: &str) -> laravel::Result<()> {
    if prefix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        Ok(())
    } else {
        Err(TenancyError::InvalidDatabasePrefix {
            prefix: prefix.to_owned(),
        }
        .into_error())
    }
}

/// Read the application's `TenancyConfig` section.
pub(crate) fn with_config<R>(read: impl FnOnce(&TenancyConfig) -> R) -> laravel::Result<R> {
    let config = laravel::config();
    let section = config
        .get::<TenancyConfig>()
        .ok_or_else(|| TenancyError::NotConfigured.into_error())?;

    Ok(read(section))
}

/// When the central-connection rule refuses a query that names a tenant table, in
/// database-per-tenant mode.
///
/// Tenant tables are the tables of models declared with `tenant_model!` or `belongs_to_tenant!`,
/// plus [`TenancyConfig::tenant_tables`]. The rule is a backstop behind the scope check that every
/// tenant-scoped helper makes: it catches plain model queries and raw SQL, which don't go through
/// those helpers.
///
/// A query "names" a tenant table when the table's name appears anywhere in it as a word or
/// quoted identifier, in every reading of the dialect: a column or alias of the same name counts
/// too, which errs on the side of refusing. A statement the reader can't classify (a control
/// character, a byte outside ASCII outside quotes, PostgreSQL's `U&` forms, braces, SQLite's
/// string-as-identifier) is refused whenever the rule applies.
///
/// ```
/// use laravel_rust_tenancy::CentralTableRule;
///
/// assert_eq!(CentralTableRule::default(), CentralTableRule::WhileInTenantScope);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CentralTableRule {
    /// Rule A, the default. While a tenant scope is active, refuse a query on the central
    /// connection that names a tenant table. That catches tenant code whose connection the
    /// framework reset, such as a job run inline. Central code is never affected.
    /// [`TenancyConfig::shared_tables`] isn't consulted: use `tenancy::central` to reach a
    /// central table from inside a tenant scope.
    #[default]
    WhileInTenantScope,
    /// Rule B, opt-in. Refuse a query on the central connection that names a tenant table
    /// **always**, except tables in [`TenancyConfig::shared_tables`]. That also catches tenant
    /// code that lost its scope entirely, such as a streamed response body or a task spawned
    /// without the scope. Use it when tenant tables don't exist in the central database.
    Always,
}

/// How a tenant role's password is given to a PostgreSQL server: see
/// [`TenancyConfig::tenant_user_passwords`].
///
/// ```
/// use laravel_rust_tenancy::TenantUserPasswords;
///
/// assert_eq!(TenantUserPasswords::default(), TenantUserPasswords::Scram);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TenantUserPasswords {
    /// The default. The server is sent a SCRAM-SHA-256 verifier the package computes
    /// (`PASSWORD 'SCRAM-SHA-256$4096:…'`), never the password itself.
    #[default]
    Scram,
    /// The server is sent the password itself (`PASSWORD '…'`), and computes its own verifier.
    /// For servers that refuse verifiers, such as Laravel Cloud's Serverless Postgres (Neon).
    ///
    /// The application refuses to boot with it unless the admin connection is on loopback (or a
    /// Unix socket) or uses TLS with full certificate verification (`sslmode=verify-full`), and
    /// a [registered server](crate::servers) added with `--insecure-plaintext` off loopback is
    /// refused. There is no override. The server may still log the statement: on a managed
    /// service, its operator controls those logs.
    Plaintext,
}

/// How tenants are isolated.
///
/// ```
/// use laravel_rust_tenancy::Mode;
///
/// assert_eq!(Mode::default(), Mode::Database);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Each tenant has its own database, reached through its own connection.
    #[default]
    Database,
    /// Tenants share one database, and rows carry a tenant column.
    SingleDatabase,
}

/// What a request gets when its tenant can't be resolved.
///
/// ```
/// use laravel_rust_tenancy::Unresolved;
///
/// assert_eq!(Unresolved::default(), Unresolved::NotFound);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unresolved {
    /// Respond with `404 Not Found`.
    #[default]
    NotFound,
    /// Continue as the central application, with no tenant.
    Central,
}

/// Where the package reads the host that chooses the tenant and decides whether a request is
/// central.
///
/// `trust_proxies` in Laravel is for the scheme: it makes `X-Forwarded-Proto` count, so URLs
/// and secure cookies are right behind a TLS-terminating proxy. It also makes the framework's
/// `Request::host()` follow `X-Forwarded-Host`, which many proxies pass through from the client
/// unchanged. The package therefore ignores forwarded hosts unless the application opts in.
///
/// ```
/// use laravel_rust_tenancy::HostSource;
///
/// assert_eq!(HostSource::default(), HostSource::Host);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostSource {
    /// The default. The request's `Host` header (or, over HTTP/2, its `:authority`), ignoring
    /// `X-Forwarded-Host` even when a proxy is trusted. The proxy must pass `Host` through:
    /// nginx's `proxy_set_header Host $host;`, which load balancers do by default.
    #[default]
    Host,
    /// The first `X-Forwarded-Host` from a trusted proxy, falling back to `Host`, as the
    /// framework's `Request::host()` reads it. Choose it only when every proxy in front of the
    /// application **overwrites** `X-Forwarded-Host`. A request carrying more than one
    /// forwarded-host value (two headers, or a comma-separated list) is refused with
    /// [`TenancyError::AmbiguousHost`](crate::TenancyError::AmbiguousHost), because a proxy that
    /// appends instead of overwriting leaves the client's value first.
    ForwardedHost,
}

#[cfg(test)]
mod tests {
    use super::TenancyConfig;

    #[test]
    #[allow(deprecated)]
    fn the_deprecated_names_still_work() {
        let mut config = TenancyConfig::default();
        assert_eq!(config.account_prefix(), "tnt_");
        assert!(!config.accounts_switched_on());

        // The old prefix is used while the new one is at its default.
        config.mysql_tenant_user_prefix = "old_".into();
        assert_eq!(config.account_prefix(), "old_");
        // The new one wins once it's set.
        config.tenant_user_prefix = "new_".into();
        assert_eq!(config.account_prefix(), "new_");

        config.mysql_tenant_users = true;
        assert!(config.accounts_switched_on());
        config.mysql_tenant_users = false;
        config.tenant_database_users = true;
        assert!(config.accounts_switched_on());
    }
}
