//! Helpers for testing a tenant-aware application, behind the `testing` feature.
//!
//! Enable the feature in your application's dev-dependencies only:
//!
//! ```toml
//! [dev-dependencies]
//! laravel-rust-tenancy = { version = "0.1.0-beta.1", features = ["testing"] }
//! ```
//!
//! - [`as_tenant`] runs a future as a tenant, like [`tenancy::run`], with the future boxed, as
//!   test bodies holding the framework's large query futures need.
//! - [`with_tenant_database`] creates a tenant's database, runs the registered tenant migrations,
//!   runs the test body, and drops the database afterwards, even when the body panics.
//!
//! ```no_run
//! use laravel_rust_tenancy::testing::{as_tenant, with_tenant_database};
//! # use laravel_rust_tenancy::Tenant;
//! # #[derive(Clone)] struct Team(String);
//! # impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
//!
//! # async fn example() -> laravel::Result<()> {
//! // A key unique to this test run, so parallel tests never share a database.
//! let team = Team(format!("test_{}", std::process::id()));
//!
//! with_tenant_database(&team, async {
//!     as_tenant(&team, async {
//!         // Queries here run on the team's freshly migrated database.
//!     })
//!     .await
//!     .unwrap();
//! })
//! .await?;
//! # Ok(()) }
//! ```

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt as _;

use crate::config::with_config;
use crate::connections::TenantConnections;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::migrations::TenantMigrations;
use crate::{Mode, TenancyError, Tenant, TenantKey, tenancy};

/// Run `future` as `tenant`, as [`tenancy::run`] does. It takes anything that can be awaited,
/// such as a model's create builder, and boxes it, so a test that awaits large framework futures
/// doesn't overflow a test thread's stack.
///
/// # Errors
///
/// As [`tenancy::run`]: an invalid key, or a connection that can't be registered.
pub async fn as_tenant<T: Tenant, F: IntoFuture>(
    tenant: &T,
    future: F,
) -> laravel::Result<F::Output> {
    Box::pin(tenancy::run(tenant, future.into_future())).await
}

/// Create `tenant`'s database, run the tenant migrations if a [`TenantMigrations`] service is
/// registered, run `body`, then drop the database, even if `body` panics (the panic is then
/// resumed). Database-per-tenant mode only.
///
/// `body` runs outside the tenant scope: use [`as_tenant`] inside it. Give each test its own
/// tenant key, such as one that includes `std::process::id()` and the test's name, so tests that
/// run in parallel never share a database.
///
/// The database is created and dropped with [`AnyDatabaseManager::from_config`], so only
/// names that start with the configured `database_prefix` are touched. A database that already
/// exists is refused rather than reused, so a test never runs against leftover data: drop it with
/// `tenants:drop-database --tenant=KEY --force --orphan`.
///
/// # Errors
///
/// [`TenancyError::RequiresDatabaseMode`] outside database-per-tenant mode,
/// [`TenancyError::TestDatabaseExists`] when the database already exists, and any error
/// creating, migrating or dropping it.
///
/// # Panics
///
/// Resumes a panic from `body`, after dropping the database.
pub async fn with_tenant_database<T: Tenant, F: Future>(
    tenant: &T,
    body: F,
) -> laravel::Result<F::Output> {
    let mode = with_config(|config| config.mode)?;
    if mode != Mode::Database {
        return Err(TenancyError::RequiresDatabaseMode {
            command: "testing::with_tenant_database",
            mode,
        }
        .into_error());
    }
    let key = TenantKey::parse(tenant.tenant_key())?;
    let database = with_config(|config| crate::driver::database_name(config, &key))??;
    let manager = AnyDatabaseManager::from_config()?;
    if manager.exists(&database).await? {
        return Err(TenancyError::TestDatabaseExists { database }.into_error());
    }
    manager.create(&database).await?;

    let outcome = AssertUnwindSafe(Box::pin(async {
        if let Ok(migrations) = laravel::resolve::<TenantMigrations>().await {
            let migrations: Arc<TenantMigrations> = migrations.into();
            as_tenant(tenant, async move {
                migrations
                    .migrate(&laravel::db::default_connection()?)
                    .await
            })
            .await??;
        }
        Ok::<_, laravel::Error>(body.await)
    }))
    .catch_unwind()
    .await;

    // Close this process's pools for the tenant before dropping its database.
    if let Ok(connections) = laravel::resolve::<TenantConnections>().await {
        let connections: Arc<TenantConnections> = connections.into();
        connections.forget(&tenant.connection_name());
    }
    let dropped = manager.drop(&database).await;

    match outcome {
        Err(panic) => std::panic::resume_unwind(panic),
        Ok(result) => {
            let output = result?;
            dropped?;
            Ok(output)
        }
    }
}
