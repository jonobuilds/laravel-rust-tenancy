//! Console commands: one that runs as a team through `tenants:run`, and a central one that
//! visits every team itself.

use std::num::NonZeroUsize;
use std::sync::{Mutex, PoisonError};

use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{Tenants, tenancy};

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

/// Print every team's project count, counting up to four teams at once.
///
/// A central command: it enters each team's scope itself, with `Tenants::run_each_concurrent`.
#[command("projects:report")]
async fn report(tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
    let counts = Mutex::new(Vec::new());
    let results = tenants
        .run_each_concurrent(
            NonZeroUsize::new(100).expect("non-zero"),
            NonZeroUsize::new(4).expect("non-zero"),
            |key| {
                let counts = &counts;
                async move {
                    let count = Project::for_tenant()?.get().await?.len();
                    counts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!("{key}: {count} projects"));
                    Ok(())
                }
            },
        )
        .await?;
    let mut lines = counts.into_inner().unwrap_or_else(PoisonError::into_inner);
    lines.sort();
    for line in lines {
        console.line(line);
    }
    let mut failed = 0;
    for (key, result) in results {
        if let Err(error) = result {
            failed += 1;
            console.error(format!("{key}: {error}"));
        }
    }
    Ok(u8::from(failed > 0))
}
