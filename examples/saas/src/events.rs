//! Events the example broadcasts, on the current team's channels only.

use laravel::broadcast::{Broadcast, Channel};
use laravel::event::Event;
use laravel_rust_tenancy::broadcast;

/// A project was created. Broadcast on `private-tenant.{team}.projects`.
#[derive(Event)]
#[event(broadcast)]
pub struct ProjectCreated {
    /// The new project.
    pub project_id: i64,
}

impl Broadcast for ProjectCreated {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![broadcast::private("projects")?])
    }
}
