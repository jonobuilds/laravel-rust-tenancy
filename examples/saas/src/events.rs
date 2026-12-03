//! Events the example broadcasts, on the current team's channels only.

use laravel::broadcast::{Broadcast, Channel};
use laravel::event::Event;
use laravel_rust_tenancy::broadcast;

/// A project was created. Broadcast on `private-tenant.{team}.projects`.
///
/// Published `immediately`, not through the queue: the example runs no queue worker and has no
/// `jobs` table. With `BROADCAST_CONNECTION` unset the framework discards it; set it to `reverb`
/// to deliver it.
#[derive(Event)]
#[event(broadcast(immediately))]
pub struct ProjectCreated {
    /// The new project.
    pub project_id: i64,
}

impl Broadcast for ProjectCreated {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![broadcast::private("projects")?])
    }
}
