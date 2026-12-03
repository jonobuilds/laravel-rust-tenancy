//! Seeders that run in each tenant's database, with `tenants:seed`.
//!
//! The framework's `#[seeder]` functions seed the central database with `db:seed`. Tenant
//! seeders are registered separately, as a [`TenantSeeders`] service, so a central seeder never
//! runs in a tenant's database by accident, and the other way round:
//!
//! ```no_run
//! use laravel::Application;
//! use laravel_rust_tenancy::seeders::TenantSeeders;
//!
//! async fn demo_projects() -> laravel::Result<()> {
//!     // Runs inside the tenant's scope, on its connection.
//!     laravel::db::default_connection()?
//!         .query("INSERT INTO projects (name) VALUES ('Welcome')")
//!         .statement()
//!         .await?;
//!     Ok(())
//! }
//!
//! let app = Application::configure()
//!     .with_services(|app| {
//!         app.instance(TenantSeeders::new().add("demo_projects", demo_projects));
//!     })
//!     .create();
//! ```
//!
//! `tenants:seed` runs every registered seeder, in order, for each selected tenant, or one with
//! `--seeder=NAME`. Each runs inside [`tenancy::run`](crate::tenancy::run): in
//! database-per-tenant mode on the tenant's database, and in single-database mode with the
//! tenant in scope, so `for_tenant()` and the write guard apply.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

type Seed =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = laravel::Result<()>> + Send>> + Send + Sync>;

/// The application's tenant seeders: see [the module](self).
#[derive(Clone, Default)]
pub struct TenantSeeders {
    seeders: Vec<(&'static str, Seed)>,
}

impl std::fmt::Debug for TenantSeeders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.seeders.iter().map(|(name, _)| name))
            .finish()
    }
}

impl TenantSeeders {
    /// No seeders.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the seeder `name`, run after those added before it.
    ///
    /// # Panics
    ///
    /// Panics when `name` is already registered.
    #[must_use]
    pub fn add<F, Fut>(mut self, name: &'static str, seeder: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        assert!(
            self.seeders.iter().all(|(existing, _)| *existing != name),
            "the tenant seeder `{name}` is registered twice"
        );
        self.seeders
            .push((name, Arc::new(move || Box::pin(seeder()) as Pin<Box<_>>)));
        self
    }

    /// The seeders' names, in order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.seeders.iter().map(|(name, _)| *name).collect()
    }

    /// The seeders to run: all of them, or the one named `only`.
    pub(crate) fn select(&self, only: Option<&str>) -> laravel::Result<Vec<(&'static str, Seed)>> {
        match only {
            None => Ok(self.seeders.clone()),
            Some(name) => self
                .seeders
                .iter()
                .find(|(existing, _)| *existing == name)
                .map(|seeder| vec![seeder.clone()])
                .ok_or_else(|| {
                    laravel::Error::msg(format!(
                        "no tenant seeder is named `{name}`; registered: {}",
                        self.names().join(", ")
                    ))
                }),
        }
    }
}
