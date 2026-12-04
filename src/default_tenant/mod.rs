//! A ready-made central tenant model, behind the `default-tenant` feature.
//!
//! Applications that keep their own tenant model ignore this module. Others get:
//!
//! - a central `tenants` table (`id`, a unique `key`, `name`, the tenant's
//!   `database_identity`, an optional `primary_domain`, timestamps), its migrations ([`migrations`]), the [`TenantRecord`]
//!   model and the [`TenantRecords`] finder. The finder stores each tenant's database identity
//!   when it's provisioned and clears it when it's deprovisioned, so an orphaned database never
//!   reaches the next tenant with its key (see [`Tenant::database_identity`]);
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

use crate::{StoredIdentity, Tenant, TenantKey, tenancy};

/// A tenant: a row of the central `tenants` table.
#[model(table = "tenants")]
pub struct TenantRecord {
    /// The row's id.
    pub id: i64,
    /// The tenant key: `[a-z0-9_-]{1,64}`.
    pub key: String,
    /// A display name.
    pub name: String,
    /// The identity of the tenant's database: see [`Tenant::database_identity`]. `None` until
    /// the tenant is provisioned, and again after it's deprovisioned.
    pub database_identity: Option<String>,
    /// The custom domain the tenant's URLs are built on, one of its `tenant_domains` rows: see
    /// [`TenantDomain::make_primary`]. `None` for a tenant reached at its subdomain.
    pub primary_domain: Option<String>,
    /// When the row was created.
    pub created_at: Option<Timestamp>,
    /// When the row was last updated.
    pub updated_at: Option<Timestamp>,
}

impl Tenant for TenantRecord {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.database_identity.clone())
    }

    fn primary_domain(&self) -> Option<String> {
        self.primary_domain.clone()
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
    /// Finds [`TenantRecord`]s by key, centrally, and stores their database identities.
    pub TenantRecords, TenantRecord, key, identity = database_identity
);

/// A custom domain: a row of the central `tenant_domains` table.
#[model(table = "tenant_domains")]
pub struct TenantDomain {
    /// The row's id.
    pub id: i64,
    /// The host, as [`normalize_host`](crate::resolvers::normalize_host) gives it: lower case,
    /// without a port or trailing dot, and only ASCII letters, digits, `.` and `-` (an
    /// internationalised domain in its punycode form).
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
    /// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key,
    /// [`TenancyError::DomainNotAllowed`](crate::TenancyError::DomainNotAllowed) for an empty
    /// host, one with anything but ASCII letters, digits, `.` and `-` (attach an
    /// internationalised domain in its punycode form, `xn--…`), one of the
    /// [central domains](crate::TenancyConfig::central_domains) (compared after normalising),
    /// another tenant's subdomain of a central domain or the tenant URL domain,
    /// another tenant's primary domain (a row changed outside the package), or the insert's
    /// error, such as a domain that's taken.
    pub async fn attach(domain: &str, key: &str) -> laravel::Result<Self> {
        let key = TenantKey::parse(key)?;
        let domain = crate::resolvers::normalize_host(domain);
        if let Some(reason) = refused(&domain)? {
            return Err(crate::TenancyError::DomainNotAllowed { domain, reason }.into_error());
        }
        if Box::pin(another_tenants_primary(&domain, &key)).await? {
            return Err(crate::TenancyError::DomainNotAllowed {
                domain,
                reason: "it's still another tenant's primary domain",
            }
            .into_error());
        }
        if crate::urls::subdomain_of_another(&key, &domain)? {
            return Err(crate::TenancyError::DomainNotAllowed {
                domain,
                reason: "it's another tenant's subdomain of the tenant URL domain or a central domain",
            }
            .into_error());
        }
        Box::pin(tenancy::central(async move {
            Self::create()
                .domain(domain)
                .tenant_key(key.to_string())
                .await
        }))
        .await
    }
}

impl TenantDomain {
    /// Make `domain`, already attached to the tenant `key`, the tenant's primary domain: the
    /// host [`urls`](crate::urls) builds its URLs on, through [`Tenant::primary_domain`]. It
    /// replaces the tenant's previous primary domain, which stays attached.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key,
    /// [`TenancyError::DomainNotAttached`](crate::TenancyError::DomainNotAttached) when
    /// `domain` isn't one of the tenant's domains, or the update's error, such as when another
    /// tenant's row names the same primary domain.
    pub async fn make_primary(domain: &str, key: &str) -> laravel::Result<()> {
        let key = TenantKey::parse(key)?;
        let domain = crate::resolvers::normalize_host(domain);
        Box::pin(tenancy::central(laravel::db::transaction(async |_tx| {
            if !attached(&domain, &key).await? {
                return Err(crate::TenancyError::DomainNotAttached {
                    domain: domain.clone(),
                    key: key.to_string(),
                }
                .into_error());
            }
            TenantRecord::query()
                .filter(TenantRecord::key.eq(key.to_string()))
                .update()
                .primary_domain(Some(domain.clone()))
                .await?;
            Ok(())
        })))
        .await
    }

    /// Detach `domain` from the tenant `key`, on the central connection. When it's the tenant's
    /// primary domain, the tenant has none afterwards, and its URLs use its subdomain again.
    /// Returns whether the domain was attached to the tenant.
    ///
    /// # Errors
    ///
    /// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key, or the
    /// update's or delete's error. Nothing changes if either fails.
    pub async fn detach(domain: &str, key: &str) -> laravel::Result<bool> {
        let key = TenantKey::parse(key)?;
        let domain = crate::resolvers::normalize_host(domain);
        Box::pin(tenancy::central(laravel::db::transaction(async |_tx| {
            TenantRecord::query()
                .filter(TenantRecord::key.eq(key.to_string()))
                .filter(TenantRecord::primary_domain.eq(domain.clone()))
                .update()
                .primary_domain(None::<String>)
                .await?;
            let deleted = TenantDomain::query()
                .filter(TenantDomain::domain.eq(domain.clone()))
                .filter(TenantDomain::tenant_key.eq(key.to_string()))
                .delete()
                .await?;
            Ok(deleted > 0)
        })))
        .await
    }
}

/// Clear the tenant `key`'s primary domain, on the central connection: its URLs use its
/// subdomain again. Its domains stay attached.
///
/// # Errors
///
/// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key, or the
/// update's error.
pub async fn clear_primary_domain(key: &str) -> laravel::Result<()> {
    let key = TenantKey::parse(key)?;
    Box::pin(tenancy::central(async move {
        TenantRecord::query()
            .filter(TenantRecord::key.eq(key.to_string()))
            .update()
            .primary_domain(None::<String>)
            .await
            .map(drop)
    }))
    .await
}

/// The domains attached to the tenant `key`, read on the central connection, in domain order.
///
/// # Errors
///
/// [`TenancyError::InvalidKey`](crate::TenancyError::InvalidKey) for an invalid key, or the
/// query's error.
pub async fn domains_of(key: &str) -> laravel::Result<Vec<TenantDomain>> {
    let key = TenantKey::parse(key)?;
    let wanted = key.to_string();
    let mut rows = Box::pin(tenancy::central(async move {
        TenantDomain::query()
            .filter(TenantDomain::tenant_key.eq(wanted))
            .get()
            .await
    }))
    .await?;
    // Exactly the key, byte for byte, whatever the column's collation.
    rows.retain(|row| row.tenant_key == key.as_str());
    rows.sort_by(|a, b| a.domain.cmp(&b.domain));
    Ok(rows)
}

/// Whether `domain` is another tenant's primary domain. Only a row changed outside the package
/// leaves one that isn't attached; attaching it elsewhere would send that tenant's URLs to
/// another tenant.
async fn another_tenants_primary(domain: &str, key: &TenantKey) -> laravel::Result<bool> {
    let wanted = domain.to_owned();
    let rows = tenancy::central(async move {
        TenantRecord::query()
            .filter(TenantRecord::primary_domain.eq(wanted))
            .get()
            .await
    })
    .await?;
    Ok(rows
        .iter()
        .any(|row| row.primary_domain.as_deref() == Some(domain) && row.key != key.as_str()))
}

/// Whether `domain` is attached to `key`, byte for byte.
async fn attached(domain: &str, key: &TenantKey) -> laravel::Result<bool> {
    let rows = TenantDomain::query()
        .filter(TenantDomain::domain.eq(domain.to_owned()))
        .get()
        .await?;
    Ok(rows
        .iter()
        .any(|row| row.domain == domain && row.tenant_key == key.as_str()))
}

/// The tenant key for `host` in `tenant_domains`, read on the central connection. Pass it to
/// [`DomainResolver::new`](crate::resolvers::DomainResolver::new), which gives it the host
/// already normalised.
///
/// # Errors
///
/// Returns the query's error. An empty host, a host that [`TenantDomain::attach`] would refuse
/// (such as one that isn't ASCII) and the
/// [central domains](crate::TenancyConfig::central_domains) never resolve to a tenant, whatever
/// the table holds. The row the database returns must hold exactly the host, byte for byte,
/// whatever the column's collation.
pub async fn find_domain(host: String) -> laravel::Result<Option<String>> {
    let host = crate::resolvers::normalize_host(&host);
    if refused(&host)?.is_some() {
        return Ok(None);
    }
    let wanted = host.clone();
    let rows = Box::pin(tenancy::central(async move {
        TenantDomain::query()
            .filter(TenantDomain::domain.eq(wanted))
            .get()
            .await
    }))
    .await?;
    Ok(rows
        .into_iter()
        .find(|row| row.domain == host)
        .map(|row| row.tenant_key))
}

/// Why a normalised host can't be a tenant's domain, if it can't.
fn refused(host: &str) -> laravel::Result<Option<&'static str>> {
    if host.is_empty() {
        return Ok(Some("the host is empty"));
    }
    if !host.is_ascii() {
        return Ok(Some(
            "it isn't ASCII; attach an internationalised domain in its punycode form (xn--…)",
        ));
    }
    if !host.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
    }) {
        return Ok(Some(
            "it isn't a host name: only ASCII letters, digits, '.' and '-' are allowed",
        ));
    }
    if crate::config::with_config(|config| config.is_central_domain(host))? {
        return Ok(Some("it's a central domain"));
    }
    Ok(None)
}

/// The migrations that create the central `tenants` table and, since 0.1.0-beta.4, add its
/// `database_identity` column. Register them with `Application::configure().with_migrations(..)`;
/// they run with the application's `migrate`.
#[must_use]
pub fn migrations() -> laravel::db::Migrations {
    tenant_table_migrations()
}

laravel::db::migrations!(fn tenant_table_migrations = "src/default_tenant/migrations/tenants");

/// The migration that creates the optional central `tenant_domains` table, which needs
/// [`migrations`]'s `tenants` table. Register it after [`migrations`].
#[must_use]
pub fn domain_migrations() -> laravel::db::Migrations {
    domain_table_migrations()
}

laravel::db::migrations!(fn domain_table_migrations = "src/default_tenant/migrations/domains");
