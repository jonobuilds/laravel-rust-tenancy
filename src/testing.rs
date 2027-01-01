//! Helpers for testing a tenant-aware application, behind the `testing` feature.
//!
//! Enable the feature in your application's dev-dependencies only, with the same version and
//! driver feature as its main dependency on the package (the version below is the one these docs
//! describe):
//!
#![doc = concat!(
    "```toml\n[dev-dependencies]\nlaravel-rust-tenancy = { version = \"",
    env!("CARGO_PKG_VERSION"),
    "\", features = [\"testing\"] }\n```"
)]
//!
//! - [`as_tenant`] runs a future as a tenant, like [`tenancy::run`], with the future boxed, as
//!   test bodies holding the framework's large query futures need.
//! - [`with_tenant_database`] provisions a tenant (creates its database, runs the registered
//!   tenant migrations, marks it ready), runs the test body, and deprovisions it afterwards, even
//!   when the body panics.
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

use futures_util::FutureExt as _;

use crate::config::with_config;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::{Mode, TenancyError, Tenant, TenantEntry, TenantKey, tenancy};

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

/// Provision `tenant` (create its database, run the tenant migrations if a
/// [`TenantMigrations`](crate::migrations::TenantMigrations) service is registered, and mark it
/// ready), run `body`, then deprovision it, even if `body` panics (the panic is then resumed).
/// Database-per-tenant mode only. It runs the same code as
/// [`Tenants::provision`](crate::Tenants::provision) and
/// [`Tenants::deprovision`](crate::Tenants::deprovision).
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
    let place = crate::placement::Placement::of(tenant, &key);
    let (database, exists) = Box::pin(crate::placement::scoped(&place, async {
        let database = with_config(|config| crate::driver::database_name(config, &key))??;
        let exists = AnyDatabaseManager::from_config()?.exists(&database).await?;
        Ok::<_, laravel::Error>((database, exists))
    }))
    .await??;
    if exists {
        return Err(TenancyError::TestDatabaseExists { database }.into_error());
    }
    let entry = TenantEntry::new(tenant.clone())?;
    // Stores and clears the identity through the application's finder, when it registers one.
    let tenants = laravel::resolve::<crate::Tenants>().await.ok();
    let tenants = tenants.as_deref();

    let outcome = AssertUnwindSafe(Box::pin(async {
        crate::provisioning::provision(
            &entry,
            crate::provisioning::Steps {
                create: true,
                existing: crate::provisioning::Existing::Refuse,
                migrate: true,
            },
            "testing::with_tenant_database",
            tenants,
        )
        .await?;
        Ok::<_, laravel::Error>(body.await)
    }))
    .catch_unwind()
    .await;

    // Closes this process's pools for the tenant, then drops its database.
    let dropped = crate::provisioning::deprovision(
        &key,
        &place,
        &tenant.connection_name(),
        "testing::with_tenant_database",
        tenants,
    )
    .await;

    match outcome {
        Err(panic) => std::panic::resume_unwind(panic),
        Ok(result) => {
            let output = result?;
            dropped?;
            Ok(output)
        }
    }
}
