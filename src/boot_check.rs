//! The database-per-tenant boot check.
//!
//! `laravel::db::using_connection` changes the default connection for everything inside a tenant
//! scope, including framework drivers that fall back to the default connection. A tenant
//! request would then write its session, cache entries and queued jobs to the tenant's database.
//! In database-per-tenant mode the application must not boot while any such driver lacks an
//! explicit connection.

use laravel::config::Config;
use laravel::config::{cache, features, queue, session, workflow};

/// Every database-backed driver with no explicit connection, each with how to set it.
pub(crate) fn missing_central_connections(config: &Config, tenant_sessions: bool) -> Vec<String> {
    let mut missing = Vec::new();

    if matches!(config.session.driver, session::Driver::Database)
        && config.session.connection.is_none()
        && !tenant_sessions
    {
        missing.push("sessions: set `SESSION_CONNECTION` (`session.connection`)".to_owned());
    }

    for (name, store) in &config.cache.stores {
        if let cache::StoreConfig::Database(store) = store
            && store.connection.is_none()
        {
            missing.push(format!(
                "cache store `{name}`: set `DB_CACHE_CONNECTION` (`cache.stores[\"{name}\"].connection`)"
            ));
        }
    }

    for (name, connection) in &config.queue.connections {
        if let queue::ConnectionConfig::Database(connection) = connection
            && connection.connection.is_none()
        {
            missing.push(format!(
                "queue connection `{name}`: set `DB_QUEUE_CONNECTION` (`queue.connections[\"{name}\"].connection`)"
            ));
        }
    }

    if let queue::FailedJobs::Database(failed) = &config.queue.failed
        && failed.connection.is_none()
    {
        missing.push(
            "failed jobs: set `DB_QUEUE_FAILED_CONNECTION` (`queue.failed.connection`)".to_owned(),
        );
    }

    if config.queue.batches.connection.is_none() {
        missing.push(
            "job batches: set `queue.batches.connection` in the application's config".to_owned(),
        );
    }

    if matches!(config.features.store, features::Store::Database)
        && config.features.connection.is_none()
    {
        missing
            .push("feature flags: set `DB_FEATURE_CONNECTION` (`features.connection`)".to_owned());
    }

    for (name, store) in &config.workflow.stores {
        if let workflow::StoreConfig::Database(store) = store
            && store.connection.is_none()
        {
            missing.push(format!(
                "workflow store `{name}`: set `DB_WORKFLOW_CONNECTION` (`workflow.stores[\"{name}\"].connection`)"
            ));
        }
    }

    missing
}

/// The default cache store's name when it doesn't keep tenants' keys apart.
pub(crate) fn shared_default_cache_store(
    config: &Config,
    tenant_drivers: &[String],
) -> Option<String> {
    let name = &config.cache.default;
    (!store_is_tenant_scoped(config, name, tenant_drivers, 0)).then(|| name.clone())
}

fn store_is_tenant_scoped(
    config: &Config,
    name: &str,
    tenant_drivers: &[String],
    depth: usize,
) -> bool {
    let Some(store) = config.cache.stores.get(name) else {
        // The framework refuses to start without the default store; nothing to add.
        return true;
    };
    match store {
        cache::StoreConfig::Discard => true,
        cache::StoreConfig::Custom(custom) => {
            let driver = custom.driver.to_ascii_lowercase();
            driver == crate::cache::MEMORY_DRIVER
                || driver == crate::cache::DATABASE_DRIVER
                || driver == crate::cache::REDIS_DRIVER
                || tenant_drivers
                    .iter()
                    .any(|tenant| tenant.eq_ignore_ascii_case(&driver))
        }
        cache::StoreConfig::Failover(failover) => {
            depth < 8
                && failover
                    .stores
                    .iter()
                    .all(|store| store_is_tenant_scoped(config, store, tenant_drivers, depth + 1))
        }
        _ => false,
    }
}
