//! The central `Team` model, which is the tenant, and the tenant `Project` model.

use laravel::model::model;
use laravel_rust_tenancy::{Tenant, tenant_model};

/// A team, in the central database. Its slug is its tenant key and its subdomain.
#[model]
pub struct Team {
    pub id: i64,
    pub slug: String,
    pub name: String,
}

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.slug.clone()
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
