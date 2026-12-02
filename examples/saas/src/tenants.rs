//! How the application finds its tenants, and the migrations every tenant database gets.

use std::num::NonZeroUsize;

use laravel::db::col;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::TenantFinder;
use laravel_rust_tenancy::{TenantKey, tenant_migration};

use crate::models::Team;

/// Finds teams in the central database by slug.
#[derive(Debug, Clone, Copy)]
pub struct Teams;

impl TenantFinder for Teams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Team::query()
            .filter(col("slug").eq(key.as_str().to_owned()))
            .first()
            .await
    }

    /// A keyset query, so the `tenants:*` commands never load every team at once.
    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Team>> {
        let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
        Team::query()
            .filter(col("slug").gt(after))
            .order_by("slug")
            .limit(u64::try_from(limit.get()).unwrap_or(u64::MAX))
            .get()
            .await
    }
}

/// The migrations that run in every tenant database, with `tenants:migrate`.
#[must_use]
pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    )
}

#[path = "../database/tenant_migrations/2026_12_02_000001_create_projects_table.rs"]
mod create_projects_table;
