//! The central `Team` model, which is the tenant, and the tenant `Project` model.

use laravel::model::model;
use laravel_rust_tenancy::{StoredIdentity, Tenant, tenant_model};

/// A team, in the central database. Its slug is its tenant key and its subdomain.
#[model]
pub struct Team {
    pub id: i64,
    pub slug: String,
    pub name: String,
    /// The identity of the team's database, stored when it's provisioned. A request is served
    /// only a database whose marker carries this identity.
    pub database_identity: Option<String>,
    /// The registered database server the team's database is on (`tenants:server-add`), or
    /// `None` for the default server.
    pub database_server: Option<String>,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.database_identity.clone())
    }

    fn database_server(&self) -> Option<String> {
        self.database_server.clone()
    }
}

/// A project, in its team's own database.
#[model]
pub struct Project {
    pub id: i64,
    pub name: String,
}

// Database-per-tenant mode: the tenant's connection isolates the rows. This also declares
// `projects` as a tenant table, so the central-connection rule watches for it.
tenant_model!(Project);
