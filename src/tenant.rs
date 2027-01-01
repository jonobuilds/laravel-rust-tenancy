/// A tenant, implemented by the application on its own model.
///
/// ```
/// use laravel_rust_tenancy::Tenant;
///
/// #[derive(Clone)]
/// struct Team { id: u64 }
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.id.to_string() }
/// }
///
/// assert_eq!(Team { id: 7 }.connection_name(), "tenant_7");
/// ```
pub trait Tenant: Send + Sync + Clone + 'static {
    /// A stable identifier, stored in context and in job payloads.
    ///
    /// It must be 1 to 64 lowercase ASCII letters, digits, `_` or `-` (`[a-z0-9_-]`); an uppercase key is rejected, not folded. [`tenancy::run`](crate::tenancy::run)
    /// rejects any other key.
    fn tenant_key(&self) -> String;

    /// In database-per-tenant mode, the name of this tenant's database connection.
    fn connection_name(&self) -> String {
        format!("tenant_{}", self.tenant_key())
    }

    /// The identity of this tenant's database, as the application stored it on the tenant's row.
    ///
    /// Provisioning gives every tenant database a random identity, kept in the database's
    /// provisioning marker and returned in
    /// [`ProvisionReport::identity`](crate::provisioning::ProvisionReport::identity). When the
    /// application stores it on the tenant's row and returns it here, the package compares it
    /// with the database's marker whenever it registers the tenant's connection, at every
    /// revalidation, and on every scope entry against the identity the connection was
    /// registered with. A database whose identity differs is refused with
    /// [`TenancyError::DatabaseIdentityMismatch`](crate::TenancyError::DatabaseIdentityMismatch),
    /// never served: a database left behind by an earlier tenant with the same key (an
    /// *orphan*) never reaches the next one.
    ///
    /// The default, [`StoredIdentity::Untracked`], keeps the behaviour of 0.1.0-beta.3: the
    /// database is trusted by its name and marker alone, and orphan protection is off. The
    /// package logs a warning once per process when it registers an untracked tenant.
    ///
    /// ```
    /// use laravel_rust_tenancy::{StoredIdentity, Tenant};
    ///
    /// #[derive(Clone)]
    /// struct Team { slug: String, database_identity: Option<String> }
    ///
    /// impl Tenant for Team {
    ///     fn tenant_key(&self) -> String { self.slug.clone() }
    ///
    ///     fn database_identity(&self) -> StoredIdentity {
    ///         StoredIdentity::from_column(self.database_identity.clone())
    ///     }
    /// }
    ///
    /// let new = Team { slug: "acme".into(), database_identity: None };
    /// assert_eq!(new.database_identity(), StoredIdentity::NotStored);
    /// ```
    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::Untracked
    }

    /// The [registered database server](crate::servers) this tenant's database is on, by name,
    /// as the application stored it on the tenant's row. The default, `None`, is the template
    /// connection's server.
    ///
    /// A name the registry (`tenant_database_servers`) doesn't hold fails closed with
    /// [`TenancyError::ServerNotApproved`](crate::TenancyError::ServerNotApproved). Moving a
    /// tenant to another server isn't supported: its database, account and data stay where they
    /// were made.
    fn database_server(&self) -> Option<String> {
        None
    }

    /// The name of this tenant's database, when it isn't the default one
    /// ([`database_prefix`](crate::TenancyConfig::database_prefix) and then the key). Return the
    /// name from a column of the tenant's row, so it can be chosen once, at signup.
    ///
    /// The name must start with `database_prefix`, and after it have only what a key may: 1 to 64
    /// lowercase letters, digits, `_` or `-`. The tenant must store its database's identity
    /// ([`database_identity`](Self::database_identity)), which is what shows the database is its
    /// own when two rows give one name, and the finder must implement
    /// [`TenantFinder::chunk`](crate::resolvers::TenantFinder::chunk), so a database can be traced to
    /// its tenant. Otherwise the tenant is refused with
    /// [`TenancyError::TenantDatabaseName`](crate::TenancyError::TenantDatabaseName). Changing it
    /// later renames nothing: rename the database itself as well.
    ///
    /// ```
    /// use laravel_rust_tenancy::{StoredIdentity, Tenant};
    ///
    /// #[derive(Clone)]
    /// struct Team { slug: String, database: Option<String>, database_identity: Option<String> }
    ///
    /// impl Tenant for Team {
    ///     fn tenant_key(&self) -> String { self.slug.clone() }
    ///     fn database_name(&self) -> Option<String> { self.database.clone() }
    ///     fn database_identity(&self) -> StoredIdentity {
    ///         StoredIdentity::from_column(self.database_identity.clone())
    ///     }
    /// }
    /// ```
    fn database_name(&self) -> Option<String> {
        None
    }

    /// Whether this tenant has a database of its own, the default, or a schema in the central
    /// database (PostgreSQL only). Return it from a column of the tenant's row: tenants with
    /// databases and tenants with schemas can be mixed, and are made, migrated and dropped by the
    /// same calls and commands.
    ///
    /// A tenant with a schema must store its database's identity
    /// ([`database_identity`](Self::database_identity)), its finder must implement
    /// [`TenantFinder::chunk`](crate::resolvers::TenantFinder::chunk), and it can't be on a
    /// [registered server](Self::database_server); otherwise it's refused with
    /// [`TenancyError::TenantSchema`](crate::TenancyError::TenantSchema). Changing this later moves
    /// nothing: the tenant's data stays where it was made.
    fn isolation(&self) -> Isolation {
        Isolation::Database
    }

    /// The host the tenant is reached at when it isn't its subdomain, such as a custom domain
    /// `app.acme.com`. [`urls`](crate::urls) builds the tenant's URLs on it. The default, `None`,
    /// uses the tenant's subdomain.
    fn primary_domain(&self) -> Option<String> {
        None
    }
}

/// What a tenant has to itself in database-per-tenant mode: see [`Tenant::isolation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Isolation {
    /// A database.
    #[default]
    Database,
    /// A schema in the central database, named as the tenant's database would be. PostgreSQL only.
    ///
    /// It's cheaper than a database: no pool can be shared, but the server keeps far less for
    /// each, and one backup of the central database holds them all. It's also a weaker wall: give
    /// each tenant a role of its own
    /// ([`tenant_database_users`](crate::TenancyConfig::tenant_database_users)) to have the server
    /// keep tenants out of each other's schemas and the central tables.
    Schema,
}

/// What the application stored as a tenant's database identity: see
/// [`Tenant::database_identity`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum StoredIdentity {
    /// The application doesn't track database identities. The database is trusted by its name
    /// and marker, as before 0.1.0-beta.4, and an orphaned database reaches the next tenant
    /// with its key.
    #[default]
    Untracked,
    /// The application tracks identities and has none for this tenant yet: it hasn't been
    /// provisioned, or its database was deprovisioned. A request is refused: with
    /// [`TenancyError::TenantNotReady`](crate::TenancyError::TenantNotReady) while no ready
    /// database exists, and with
    /// [`TenancyError::DatabaseIdentityMismatch`](crate::TenancyError::DatabaseIdentityMismatch)
    /// when one does, since it isn't this tenant's.
    NotStored,
    /// The identity stored on the tenant's row.
    Stored(String),
}

impl StoredIdentity {
    /// From a nullable column: `NotStored` for `None`, otherwise `Stored`. An empty string counts
    /// as `NotStored`.
    ///
    /// ```
    /// use laravel_rust_tenancy::StoredIdentity;
    ///
    /// assert_eq!(StoredIdentity::from_column(None), StoredIdentity::NotStored);
    /// assert_eq!(
    ///     StoredIdentity::from_column(Some("0f3a".into())),
    ///     StoredIdentity::Stored("0f3a".into())
    /// );
    /// ```
    #[must_use]
    pub fn from_column(column: Option<String>) -> Self {
        match column {
            Some(identity) if !identity.is_empty() => Self::Stored(identity),
            _ => Self::NotStored,
        }
    }

    /// Whether the application tracks identities: anything but `Untracked`.
    #[must_use]
    pub const fn is_tracked(&self) -> bool {
        !matches!(self, Self::Untracked)
    }

    /// Whether a database whose marker has `identity` and `ready` may be served for this tenant.
    /// `Untracked` accepts anything.
    pub(crate) fn accepts(&self, identity: Option<&str>) -> bool {
        match self {
            Self::Untracked => true,
            Self::NotStored => false,
            Self::Stored(stored) => identity == Some(stored.as_str()),
        }
    }
}
