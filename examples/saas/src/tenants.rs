//! How the application finds its tenants, and the migrations every tenant database gets.

use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::seeders::TenantSeeders;
use laravel_rust_tenancy::{tenant_finder, tenant_migration};

use crate::models::Team;

tenant_finder!(
    /// Finds teams in the central database by slug, and walks them in slug order (a keyset
    /// query), so the `tenants:*` commands never load every team at once. `tenant_finder!`
    /// writes the `TenantFinder` implementation; `tests/tenants.rs` checks it against the one
    /// this example used to write by hand. `identity = database_identity` makes provisioning
    /// store each team's database identity in that column, and deprovisioning clear it.
    pub Teams, Team, slug, identity = database_identity
);

/// The migrations that run in every tenant database, with `tenants:migrate`.
#[must_use]
pub fn tenant_migrations() -> TenantMigrations {
    TenantMigrations::new().add(
        "2026_12_02_000001_create_projects_table",
        tenant_migration!(create_projects_table::migrate),
    )
}

/// The seeders `tenants:seed` runs in every team's database.
#[must_use]
pub fn tenant_seeders() -> TenantSeeders {
    TenantSeeders::new().add("welcome_project", welcome_project)
}

/// A first project for every team.
async fn welcome_project() -> laravel::Result<()> {
    crate::models::Project::create()
        .name("Welcome to your team")
        .await?;
    Ok(())
}

#[path = "../database/tenant_migrations/2026_12_02_000001_create_projects_table.rs"]
mod create_projects_table;
