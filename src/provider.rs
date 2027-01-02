use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::context::Context;
use laravel::foundation::ServiceProvider;
use laravel::routing::RouteTable;
use laravel_workflow::context::Internals as _;

use laravel::cache::MemoryStore;

use crate::boot_check::{missing_central_connections, shared_default_cache_store};
use crate::cache::TenantStore;
use crate::connections::TenantConnections;
use crate::middleware::BindSessionToTenant;
use crate::{Mode, TenancyConfig, TenancyError};

/// Registers the package with an application.
///
/// In [`Mode::Database`], the application fails to boot with
/// [`TenancyError::EmptyDatabasePrefix`] when `database_prefix` is empty, and with
/// [`TenancyError::CentralConnectionsUnset`] while any database-backed session, cache, queue,
/// failed-job, batch, feature flag or workflow driver has no explicit connection. Without one,
/// that driver would follow the tenant connection inside tenant scopes. The error lists every
/// missing setting. In either mode it fails with [`TenancyError::SharedDefaultCacheStore`] while
/// the default cache store doesn't keep tenants' keys apart, unless
/// [`allow_shared_default_cache`](TenancyConfig::allow_shared_default_cache) is set, with
/// [`TenancyError::UnboundStatefulApi`] while `stateful_api()` is on and an `api` route doesn't
/// have [`BindSessionToTenant`], unless
/// [`allow_unbound_stateful_api`](TenancyConfig::allow_unbound_stateful_api) is set, and with
/// [`TenancyError::WorkflowStoreNotTenantAware`] while the default workflow store isn't a
/// [`tenancy`](crate::workflows) store.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_rust_tenancy::TenancyServiceProvider;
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
        // Workflows: wrap the store `WORKFLOW_STORE` chose, before the application's config runs.
        crate::workflows::wrap_default(config);
    }

    #[allow(clippy::too_many_lines, reason = "everything registered, in one list")]
    fn register(&self, app: &mut Registrar) {
        app.singleton(|_app| async { Ok(TenantConnections::default()) });
        app.cache()
            .extend(crate::cache::MEMORY_DRIVER, |_app, _definition| async {
                Ok(TenantStore::new(MemoryStore::default()))
            });
        app.cache().extend(
            crate::cache::DATABASE_DRIVER,
            |app, definition| async move {
                use crate::cache::{DatabaseStore, DatabaseStoreSettings};
                let settings = definition
                    .settings::<DatabaseStoreSettings>()
                    .cloned()
                    .unwrap_or_default();
                // Always a named connection: inside a tenant scope the default is the tenant's.
                let config = app.config();
                let tenancy = config.section::<TenancyConfig>();
                let connection = if settings.connection.is_empty() {
                    tenancy
                        .central_connection
                        .clone()
                        .unwrap_or_else(|| config.database.default.clone())
                } else {
                    settings.connection.clone()
                };
                // Tenant connections are registered at runtime and never take a configured
                // connection's name, so a configured connection other than the template is
                // central.
                if !config.database.connections.contains_key(&connection)
                    || connection == tenancy.template_connection
                {
                    return Err(laravel::Error::msg(format!(
                        "the tenancy-database cache store `{}` can't use the connection `{connection}`: it must be a central connection configured in `config.database.connections`, not the tenant template or a tenant's connection. Leave `DatabaseStoreSettings::connection` empty for the central connection",
                        definition.name()
                    )));
                }
                let database = app.resolve::<laravel::db::DatabaseManager>().await?;
                Ok(TenantStore::new(DatabaseStore::new(
                    database,
                    &connection,
                    &settings,
                )?))
            },
        );
        #[cfg(feature = "redis")]
        app.cache()
            .extend(crate::cache::REDIS_DRIVER, |app, definition| async move {
                use crate::cache::{RedisStore, RedisStoreSettings};
                let mut settings = definition
                    .settings::<RedisStoreSettings>()
                    .cloned()
                    .unwrap_or_default();
                if settings.prefix.is_empty() {
                    settings.prefix.clone_from(&app.config().cache.prefix);
                }
                let redis = app.resolve::<laravel::redis::RedisManager>().await?;
                Ok(TenantStore::new(RedisStore::new(
                    redis,
                    definition.name(),
                    &settings,
                )?))
            });

        app.workflow()
            .extend(crate::workflows::DRIVER, crate::workflows::build);

        app.commands()
            .add::<crate::tenant_commands::RunForTenants>()
            .add::<crate::syncing::SyncTenants>()
            .add::<crate::deletion::ScheduleDeletion>()
            .add::<crate::deletion::CancelDeletion>()
            .add::<crate::deletion::DeleteTenant>()
            .add::<crate::deletion::DeleteDueTenants>();
        #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
        app.commands()
            .add::<crate::commands::ListTenants>()
            .add::<crate::commands::TenantUsage>()
            .add::<crate::commands::MigrateTenants>()
            .add::<crate::commands::MakeTenantMigration>()
            .add::<crate::commands::TenantMigrationStatus>()
            .add::<crate::commands::MarkTenantsReady>()
            .add::<crate::commands::RecordTenantIdentities>()
            .add::<crate::commands::TenantsDown>()
            .add::<crate::commands::TenantsUp>()
            .add::<crate::commands::SeedTenants>()
            .add::<crate::commands::MigrateFreshTenants>()
            .add::<crate::commands::TenantDatabaseUsers>()
            .add::<crate::commands::CreateTenantDatabases>()
            .add::<crate::commands::DropTenantDatabase>()
            .add::<crate::commands::DropTenantDatabases>()
            .add::<crate::commands::CreatePendingDatabases>()
            .add::<crate::commands::ClearPendingDatabases>()
            .add::<crate::commands::ListPendingDatabases>()
            .add::<crate::commands::AddDatabaseServer>()
            .add::<crate::commands::ListDatabaseServers>()
            .add::<crate::commands::CheckDatabaseServers>()
            .add::<crate::commands::TrustDatabaseServer>()
            .add::<crate::commands::RemoveDatabaseServer>()
            .add::<crate::commands::Doctor>()
            .add::<crate::backup::BackupTenants>()
            .add::<crate::backup::RestoreTenant>()
            .add::<crate::schema_dump::DumpTenantSchema>();
        // In the framework's place, and only when asked for: it drops tenants' data.
        #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
        if app.config().get::<TenancyConfig>().is_some_and(|tenancy| {
            tenancy.migrate_fresh_drops_tenants && tenancy.mode == Mode::Database
        }) {
            app.commands().add::<crate::commands::MigrateFresh>();
        }
    }

    #[allow(clippy::too_many_lines, reason = "the boot checks, in order")]
    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        check_central_connections(app)?;
        check_default_cache_store(app)?;
        check_stateful_api(app)?;
        if app.config().get::<TenancyConfig>().is_some()
            && let Some(store) = crate::workflows::untenanted_default_store(app.config())
        {
            return Err(TenancyError::WorkflowStoreNotTenantAware { store }.into_error());
        }

        let Some(tenancy) = app.config().get::<TenancyConfig>().cloned() else {
            return Ok(());
        };
        crate::postgres_roles::refuse_withdrawn(&tenancy)?;
        let manager = app.resolve::<laravel::db::DatabaseManager>().await?;
        let central = tenancy
            .central_connection
            .clone()
            .unwrap_or_else(|| app.config().database.default.clone());
        crate::driver::check_drivers(&manager, &central, &tenancy)?;
        crate::rls::check_settings(&tenancy, &manager, &app.config().database.default)?;
        crate::central_guard::check_unscoped(&tenancy, &app.config().database.default)?;
        #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
        if tenancy.pending_pool_size > 0 {
            crate::pending::check_settings(&tenancy)?;
        }
        // Per-tenant PostgreSQL roles need PostgreSQL 16 and a template role with CREATEROLE:
        // asked once, here, so an application that can't use them doesn't start.
        #[cfg(feature = "postgres")]
        if tenancy.tenant_database_users
            && tenancy.mode == Mode::Database
            && let Ok(template) = manager.connection(&tenancy.template_connection)
            && template.driver() == laravel::db::Driver::Postgres
        {
            if tenancy.tenant_user_passwords == crate::TenantUserPasswords::Plaintext {
                crate::postgres_roles::check_transport(&template).await?;
            }
            crate::postgres_roles::check_server(&template).await?;
        }
        match tenancy.mode {
            Mode::SingleDatabase => {
                manager.before_executing(|query| {
                    crate::tenant_guard::check_in_tenant_scope(
                        &query.connection,
                        query.driver,
                        &query.sql,
                    )?;
                    crate::single_guard::check(&query.sql, query.driver)
                });
            }
            Mode::Database => {
                let guard = crate::central_guard::CentralGuard::new(&tenancy, central.clone());
                let connections: std::sync::Arc<TenantConnections> =
                    app.resolve::<TenantConnections>().await?;
                let started = std::sync::Arc::clone(&connections);
                let unscoped = tenancy.unscoped_connection.clone();
                let others = crate::tenant_guard::Others {
                    prefix: tenancy.database_prefix.clone(),
                    protected: [
                        crate::connections::database_of(&central),
                        crate::connections::database_of(&tenancy.template_connection),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                    enabled: tenancy.sql_backstop,
                };
                manager.before_executing(move |query| {
                    // Scopes put another connection in the default's place, so what's still on
                    // it is outside every scope.
                    if unscoped.as_deref() == Some(&*query.connection) {
                        return Err(TenancyError::UnscopedQuery {
                            connection: query.connection.clone(),
                        }
                        .into_error());
                    }
                    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
                    crate::pending::check_query(&query.connection)?;
                    started.check_query(&query.connection, query.driver, &query.sql, &others)?;
                    guard.check(&query.connection, &query.sql, query.driver)?;
                    started.started(&query.connection);
                    Ok(())
                });
                // On PostgreSQL, warn when the tenant connections' role can manage the server.
                // In the background, so boot never waits on the database; an unreachable server
                // is reported by the first query that needs it, not here.
                #[cfg(feature = "postgres")]
                if manager
                    .connection(&tenancy.template_connection)
                    .is_ok_and(|template| template.driver() == laravel::db::Driver::Postgres)
                {
                    let checked = tenancy.clone();
                    laravel::task::spawn(async move {
                        match crate::driver::postgres_role_warning(&checked).await {
                            Ok(Some(warning)) => {
                                tracing::warn!(target: "laravel_rust_tenancy", "{warning}");
                            }
                            Ok(None) => {}
                            Err(error) => tracing::debug!(
                                target: "laravel_rust_tenancy",
                                "the tenant connections' role wasn't checked: {error}"
                            ),
                        }
                    });
                }
                // A query that never reports success failed: the next scope entry checks the
                // tenant's database again. See `TenancyConfig::readiness_revalidate_interval`.
                manager.listen(move |query| connections.succeeded(&query.connection, &query.sql));
            }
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
    if tenancy.sessions_in_tenant_database
        && (!matches!(
            config.session.driver,
            laravel::config::session::Driver::Database
        ) || config.session.connection.is_some())
    {
        return Err(TenancyError::TenantSessions {
            reason: "it needs the `database` session driver, and no `session.connection`, which \
                     would keep every session there",
        }
        .into_error());
    }
    if tenancy.database_prefix.is_empty() {
        return Err(TenancyError::EmptyDatabasePrefix.into_error());
    }

    let settings = missing_central_connections(config, tenancy.sessions_in_tenant_database);
    if !settings.is_empty() {
        return Err(TenancyError::CentralConnectionsUnset { settings }.into_error());
    }
    Ok(())
}

/// In either mode, fail when `stateful_api()` is on and an `api` route doesn't bind its session to
/// the tenant, unless the application opted out with `allow_unbound_stateful_api`.
///
/// The framework puts its own middleware first on every such route, so the route table shows
/// them. Its type is private, so it's found by name, as is the framework's own JSON `404` under
/// the API's prefix, which never reads the user: `tests/api_auth.rs` fails if either changes.
fn check_stateful_api(app: &Container) -> laravel::Result<()> {
    let allowed = app
        .config()
        .get::<TenancyConfig>()
        .is_none_or(|tenancy| tenancy.allow_unbound_stateful_api);
    if allowed {
        return Ok(());
    }
    let bound = std::any::type_name::<BindSessionToTenant>();
    let Some(context) = Context::current() else {
        return Err(laravel::Error::msg(
            "the tenancy provider booted outside an application, so it can't read the routes",
        ));
    };
    let routes: Vec<String> = context
        .part::<RouteTable>()
        .iter()
        .filter(|route| !route.handler.ends_with("::routing::table::not_found"))
        .filter(|route| {
            let has = |found: fn(&str, &str) -> bool, name: &str| {
                route
                    .middleware
                    .iter()
                    .any(|middleware| found(middleware, name))
            };
            has(
                |middleware, name| middleware.ends_with(name),
                "::StatefulApi",
            ) && !has(|middleware, name| middleware == name, bound)
        })
        .map(|route| {
            let method = route.methods.first().map_or("ANY", String::as_str);
            format!("{method} {}", route.uri)
        })
        .collect();
    if routes.is_empty() {
        return Ok(());
    }
    Err(TenancyError::UnboundStatefulApi { routes }.into_error())
}

/// In either mode, fail when the default cache store doesn't keep tenants' keys apart, unless the
/// application opted out with `allow_shared_default_cache`: then warn, once, at boot.
fn check_default_cache_store(app: &Container) -> laravel::Result<()> {
    let config = app.config();
    let Some(tenancy) = config.get::<TenancyConfig>() else {
        return Ok(());
    };
    let Some(store) = shared_default_cache_store(config, &tenancy.tenant_cache_drivers) else {
        return Ok(());
    };
    if !tenancy.allow_shared_default_cache {
        return Err(TenancyError::SharedDefaultCacheStore { store }.into_error());
    }
    tracing::warn!(
        target: "laravel_rust_tenancy",
        "the default cache store `{store}` is shared by every tenant (`allow_shared_default_cache` \
         is set): tenants share login throttling, so a successful login on one tenant resets \
         another's count, and isolated commands' locks, password-reset entries and rate limits"
    );
    Ok(())
}
