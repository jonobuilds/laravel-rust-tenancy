use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;

use laravel::cache::MemoryStore;

use crate::boot_check::missing_central_connections;
use crate::cache::TenantStore;
use crate::connections::TenantConnections;
use crate::{Mode, TenancyConfig, TenancyError};

/// Registers the package with an application.
///
/// In [`Mode::Database`], the application fails to boot with
/// [`TenancyError::EmptyDatabasePrefix`] when `database_prefix` is empty, and with
/// [`TenancyError::CentralConnectionsUnset`] while any database-backed session, cache, queue,
/// failed-job, batch, feature flag or workflow driver has no explicit connection. Without one,
/// that driver would follow the tenant connection inside tenant scopes. The error lists every
/// missing setting.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_tenancy::TenancyServiceProvider;
///
/// let app = Application::configure()
///     .with_providers(|providers| {
///         providers.add(TenancyServiceProvider);
///     })
///     .create();
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct TenancyServiceProvider;

impl ServiceProvider for TenancyServiceProvider {
    fn config(&self, config: &mut Config, _env: &Env) {
        config.set(TenancyConfig::default());
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(|_app| async { Ok(TenantConnections::default()) });
        app.cache().extend(
            TenantStore::<MemoryStore>::MEMORY_DRIVER,
            |_app, _definition| async { Ok(TenantStore::new(MemoryStore::default())) },
        );

        #[cfg(feature = "postgres")]
        app.commands()
            .add::<crate::commands::ListTenants>()
            .add::<crate::commands::MigrateTenants>()
            .add::<crate::commands::TenantMigrationStatus>()
            .add::<crate::commands::CreateTenantDatabases>()
            .add::<crate::commands::DropTenantDatabase>();
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        check_central_connections(app)?;

        let single_database = app
            .config()
            .get::<TenancyConfig>()
            .map(|tenancy| tenancy.mode)
            == Some(Mode::SingleDatabase);
        if single_database {
            let manager = app.resolve::<laravel::db::DatabaseManager>().await?;
            manager.before_executing(|query| crate::models::guard_write(&query.sql));
        }
        Ok(())
    }
}

/// In [`Mode::Database`], fail when any database-backed driver has no explicit connection.
fn check_central_connections(app: &Container) -> laravel::Result<()> {
    let config = app.config();
    let Some(tenancy) = config.get::<TenancyConfig>() else {
        return Ok(());
    };
    if tenancy.mode != Mode::Database {
        return Ok(());
    }
    if tenancy.database_prefix.is_empty() {
        return Err(TenancyError::EmptyDatabasePrefix.into_error());
    }

    let settings = missing_central_connections(config);
    if settings.is_empty() {
        Ok(())
    } else {
        Err(TenancyError::CentralConnectionsUnset { settings }.into_error())
    }
}
