use std::num::NonZeroUsize;

use crate::{TenancyError, TenantKey};

/// The `tenancy` configuration section.
///
/// [`TenancyServiceProvider`](crate::TenancyServiceProvider) sets the defaults. Change them in
/// the application's config, which runs after the provider's:
///
/// ```no_run
/// use laravel::Application;
/// use laravel_tenancy::{Mode, TenancyConfig, TenancyServiceProvider};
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
    /// default is `true`. Turn it off only in tests that register connections without a server.
    pub verify_tenant_database: bool,
    /// In single-database mode, the column that holds the tenant key. The default is
    /// `tenant_id`.
    pub tenant_column: String,
    /// The most tenant connections kept registered at once. The default is 100.
    pub connection_cache_size: NonZeroUsize,
    /// What a request for an unknown tenant gets. The default is [`Unresolved::NotFound`].
    pub unresolved: Unresolved,
}

impl Default for TenancyConfig {
    /// ```
    /// use laravel_tenancy::{Mode, TenancyConfig};
    ///
    /// let config = TenancyConfig::default();
    /// assert_eq!(config.mode, Mode::Database);
    /// assert_eq!(config.tenant_column, "tenant_id");
    /// assert_eq!(config.connection_cache_size.get(), 100);
    /// ```
    fn default() -> Self {
        Self {
            mode: Mode::Database,
            central_domains: Vec::new(),
            central_connection: None,
            template_connection: "tenant_template".into(),
            database_prefix: "tenant_".into(),
            verify_tenant_database: true,
            tenant_column: "tenant_id".into(),
            connection_cache_size: NonZeroUsize::new(100).expect("100 is not zero"),
            unresolved: Unresolved::NotFound,
        }
    }
}

impl TenancyConfig {
    /// Whether `host` is one of the [central domains](Self::central_domains), ignoring ASCII
    /// case.
    ///
    /// ```
    /// use laravel_tenancy::TenancyConfig;
    ///
    /// let mut config = TenancyConfig::default();
    /// config.central_domains = vec!["example.com".into()];
    ///
    /// assert!(config.is_central_domain("Example.COM"));
    /// assert!(!config.is_central_domain("acme.example.com"));
    /// ```
    #[must_use]
    pub fn is_central_domain(&self, host: &str) -> bool {
        self.central_domains
            .iter()
            .any(|domain| domain.eq_ignore_ascii_case(host))
    }
}

impl TenancyConfig {
    /// The longest database name PostgreSQL allows, in bytes.
    pub const MAX_DATABASE_NAME_LEN: usize = 63;

    /// The name of `key`'s database: the [database prefix](Self::database_prefix) followed by
    /// the key.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabasePrefix`] when the prefix isn't ASCII letters,
    /// digits and `_`, and [`TenancyError::DatabaseNameTooLong`] when the name is longer than
    /// [`MAX_DATABASE_NAME_LEN`](Self::MAX_DATABASE_NAME_LEN).
    ///
    /// ```
    /// use laravel_tenancy::{TenancyConfig, TenantKey};
    ///
    /// let config = TenancyConfig::default();
    /// assert_eq!(config.database_name(&TenantKey::parse("acme")?)?, "tenant_acme");
    /// # Ok::<_, laravel::Error>(())
    /// ```
    pub fn database_name(&self, key: &TenantKey) -> laravel::Result<String> {
        check_database_prefix(&self.database_prefix)?;
        let name = format!("{}{key}", self.database_prefix);
        if name.len() > Self::MAX_DATABASE_NAME_LEN {
            return Err(TenancyError::DatabaseNameTooLong { name }.into_error());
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

/// How tenants are isolated.
///
/// ```
/// use laravel_tenancy::Mode;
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
/// use laravel_tenancy::Unresolved;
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
