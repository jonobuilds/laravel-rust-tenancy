//! Console commands that run as a tenant, through `tenants:run`.

use laravel::console::{Console, clap, command};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::tenancy;
use laravel_rust_tenancy::tenant_commands::TenantCommands;

use crate::models::Project;

/// The commands `tenants:run` may run for each team.
pub fn tenant_commands() -> TenantCommands {
    TenantCommands::new().add::<CountProjects>()
}

/// Print how many projects the current team has.
///
/// Registered only with `TenantCommands`, so it runs only as a team:
/// `tenants:run projects:count`, or `tenants:run projects:count --tenant=acme`.
#[derive(clap::Parser)]
#[command(name = "projects:count")]
pub struct CountProjects;

#[command]
impl CountProjects {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let team = tenancy::require_key()?;
        let count = Project::for_tenant()?.get().await?.len();
        console.line(format!("{team} has {count} projects"));
        Ok(0)
    }
}
