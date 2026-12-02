//! A ready-made central tenant model, behind the `default-tenant` feature.
//!
//! Applications that keep their own tenant model ignore this module. Others get:
//!
//! - a central `tenants` table (`id`, a unique `key`, `name`, timestamps), its migration
//!   ([`migrations`]), the [`TenantRecord`] model and the [`TenantRecords`] finder;
//! - optionally, a `tenant_domains` table ([`domain_migrations`]) and [`find_domain`], which
//!   plugs into [`DomainResolver`](crate::resolvers::DomainResolver).
//!
//! Both tables are central: they live on the central connection in database-per-tenant mode, and
//! in the shared database in single-database mode. They work on PostgreSQL, MySQL and SQLite.
//!
//! ```no_run
//! use laravel::Application;
//! use laravel_rust_tenancy::default_tenant::{self, TenantRecords};
//! use laravel_rust_tenancy::middleware::InitializeTenancy;
//! use laravel_rust_tenancy::resolvers::DomainResolver;
//! use laravel_rust_tenancy::{TenancyServiceProvider, Tenants};
//!
//! let app = Application::configure()
//!     .with_providers(|providers| {
//!         providers.add(TenancyServiceProvider);
//!     })
//!     .with_migrations(default_tenant::migrations())
//!     .with_migrations(default_tenant::domain_migrations())
//!     .with_services(|app| {
//!         app.instance(Tenants::new(TenantRecords));
//!     })
//!     .with_routing(|routing, _config| {
//!         routing.routes(|route| {
//!             route
//!                 .middleware(InitializeTenancy::new(
//!                     DomainResolver::new(default_tenant::find_domain),
//!                     TenantRecords,
//!                 ))
//!                 .group(|route| {
//!                     route.get("/", || async { "a tenant page" });
//!                 });
//!         });
//!     })
//!     .create();
//! ```

use laravel::model::model;
use laravel::time::Timestamp;

use crate::{Tenant, TenantKey, tenancy};

/// A tenant: a row of the central `tenants` table.
#[model(table = "tenants")]
pub struct TenantRecord {
    /// The row's id.
    pub id: i64,
    /// The tenant key: `[a-z0-9_-]{1,64}`.
    pub key: String,
    /// A display name.
    pub name: String,
    /// When the row was created.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,
}

impl Tenant for TenantRecord {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }
}

impl TenantRecord {
    /// Insert a tenant row on the central connection, after validating `key`. Provision its
    /// database separately, with [`Tenants::provision`](crate::Tenants::provision) or the
    /// [`ProvisionTenant`](crate::provisioning::ProvisionTenant) job; until then requests for it
    /// fail with [`TenancyError::TenantNotReady`](crate::TenancyError::TenantNotReady).
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key, or the
    /// insert's error, such as a duplicate key.
    pub async fn register(key: &str, name: &str) -> laravel::Result<Self> {
        let key = TenantKey::parse(key)?;
        let name = name.to_owned();
        Box::pin(tenancy::central(async move {
            Self::create().key(key.to_string()).name(name).await
        }))
        .await
    }
}

crate::tenant_finder!(
    /// Finds [`TenantRecord`]s by key, centrally.
    pub TenantRecords, TenantRecord, key
);

/// A custom domain: a row of the central `tenant_domains` table.
#[model(table = "tenant_domains")]
pub struct TenantDomain {
    /// The row's id.
    pub id: i64,
    /// The host, as [`normalize_host`](crate::resolvers::normalize_host) gives it: lower case,
    /// without a port or trailing dot.
    pub domain: String,
    /// The key of the tenant it belongs to.
    pub tenant_key: String,
    /// When the row was created.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,
}

impl TenantDomain {
    /// Attach `domain` to the tenant `key`, on the central connection. The domain is stored
    /// normalised, as [`find_domain`] looks it up.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key, or the
    /// insert's error, such as a domain that's taken.
    pub async fn attach(domain: &str, key: &str) -> laravel::Result<Self> {
        let key = TenantKey::parse(key)?;
        let domain = crate::resolvers::normalize_host(domain);
        Box::pin(tenancy::central(async move {
            Self::create()
                .domain(domain)
                .tenant_key(key.to_string())
                .await
        }))
        .await
    }
}

/// The tenant key for `host` in `tenant_domains`, read on the central connection. Pass it to
/// [`DomainResolver::new`](crate::resolvers::DomainResolver::new), which gives it the host
/// already normalised.
///
/// # Errors
///
/// Returns the query's error.
pub async fn find_domain(host: String) -> laravel::Result<Option<String>> {
    let host = crate::resolvers::normalize_host(&host);
    let row = Box::pin(tenancy::central(async move {
        TenantDomain::query()
            .filter(TenantDomain::domain.eq(host))
            .first()
            .await
    }))
    .await?;
    Ok(row.map(|row| row.tenant_key))
}

/// The migration that creates the central `tenants` table. Register it with
/// `Application::configure().with_migrations(..)`; it runs with the application's `migrate`.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    laravel::db::migrations!("src/default_tenant/migrations/tenants")
}

/// The migration that creates the optional central `tenant_domains` table, which needs
/// [`migrations`]'s `tenants` table. Register it after [`migrations`].
#[must_use]
pub fn domain_migrations() -> laravel::db::Migrations {
    laravel::db::migrations!("src/default_tenant/migrations/domains")
}
