//! Maintenance mode for one tenant at a time, in database-per-tenant mode.
//!
//! A tenant in maintenance answers every request with
//! [`TenancyError::TenantInMaintenance`] (`503`) before any tenant code runs, and its queued
//! jobs are released back onto the queue instead of running or failing. Other tenants carry on.
//!
//! The state lives in the tenant's own database, in its provisioning marker
//! (`tenant_provisioning`), so it follows the tenant across processes. Each process reads it with
//! the rest of the marker: when it registers the tenant's connection, and at each revalidation
//! ([`readiness_revalidate_interval`](crate::TenancyConfig::readiness_revalidate_interval), 30
//! seconds by default). So `tenants:down` takes effect at once in the process that ran it, and
//! in other processes **within the revalidation interval**, at no cost per request. Set
//! [`check_tenant_maintenance_per_request`](crate::TenancyConfig::check_tenant_maintenance_per_request)
//! to read it on every request and job instead: one small query each, on the tenant's
//! connection.
//!
//! Put tenants down and up with the `tenants:down` and `tenants:up` commands, or with [`down`]
//! and [`up`]:
//!
//! ```no_run
//! use laravel_rust_tenancy::maintenance::{self, Maintenance};
//! # async fn example(tenants: &laravel_rust_tenancy::Tenants) -> laravel::Result<()> {
//! # let key = laravel_rust_tenancy::TenantKey::parse("acme")?;
//! let acme = tenants.find(&key).await?.expect("a tenant");
//! maintenance::down(&acme, Maintenance::new().message("Upgrading").retry_after(600)).await?;
//! // … migrate it, restore it …
//! maintenance::up(&acme).await?;
//! # Ok(()) }
//! ```
//!
//! Single-database mode has no tenant databases to keep the state in: [`down`], [`up`] and the
//! commands refuse with [`TenancyError::RequiresDatabaseMode`].

use laravel::db::Connection;

use crate::config::with_config;
use crate::{Mode, TenancyError, tenancy};

/// The marker's columns for maintenance, added to the table the first time a tenant goes down.
const SINCE: &str = "maintenance_since";
const MESSAGE: &str = "maintenance_message";
const RETRY: &str = "maintenance_retry_after";

/// The marker's maintenance columns.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub(crate) const COLUMNS: [(&str, &str); 3] = [
    (SINCE, "VARCHAR(64)"),
    (MESSAGE, "VARCHAR(1000)"),
    (RETRY, "BIGINT"),
];

/// A tenant's maintenance: when it started, an optional message and an optional hint of how many
/// seconds to wait.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Maintenance {
    /// When it started, as RFC 3339 text. Set by [`down`].
    pub since: Option<String>,
    /// A message for operators and the error's log line. It isn't shown to visitors.
    pub message: Option<String>,
    /// How long clients should wait, in seconds, and how long released jobs wait before they're
    /// tried again (60 seconds when unset).
    pub retry_after: Option<u64>,
}

impl Maintenance {
    /// Maintenance with no message and no retry hint.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// With a message.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// With a retry hint, in seconds.
    #[must_use]
    pub const fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// How long a released job waits: [`retry_after`](Self::retry_after), or 60 seconds.
    pub(crate) fn release_delay(&self) -> u64 {
        self.retry_after.unwrap_or(60).clamp(1, 86_400)
    }
}

/// In database-per-tenant mode inside a tenant scope, the current tenant's maintenance: as its
/// connection's registration last read it from the marker (at registration or revalidation),
/// or read now with
/// [`check_tenant_maintenance_per_request`](crate::TenancyConfig::check_tenant_maintenance_per_request).
/// `None` when it isn't down, outside a tenant scope, in single-database mode, and with
/// [`check_tenant_readiness`](crate::TenancyConfig::check_tenant_readiness) off.
pub(crate) async fn current() -> laravel::Result<Option<Maintenance>> {
    // The state is in the marker the readiness check reads; with that check off (tests that
    // never connect), there's nothing to read it from.
    let (checked, per_request) = with_config(|config| {
        (
            config.mode == Mode::Database && config.check_tenant_readiness,
            config.check_tenant_maintenance_per_request,
        )
    })?;
    if !checked {
        return Ok(None);
    }
    let Some(name) = tenancy::current_connection()? else {
        return Ok(None);
    };
    if per_request {
        return read(&laravel::db::default_connection()?).await;
    }
    let connections = laravel::resolve::<crate::connections::TenantConnections>().await?;
    Ok(connections.maintenance_of(&name, tenancy::current_registration()))
}

/// This process's registration of `tenant` learns `maintenance` at once.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
async fn note_locally(
    tenant: &crate::TenantEntry,
    maintenance: Option<Maintenance>,
) -> laravel::Result<()> {
    let connections = laravel::resolve::<crate::connections::TenantConnections>().await?;
    connections.set_maintenance(tenant.connection_name(), maintenance);
    Ok(())
}

/// Fail with [`TenancyError::TenantInMaintenance`] when the current tenant is down.
pub(crate) async fn refuse_if_down() -> laravel::Result<()> {
    match current().await? {
        None => Ok(()),
        Some(maintenance) => Err(TenancyError::TenantInMaintenance {
            key: tenancy::require_key()?,
            retry_after: maintenance.retry_after,
        }
        .into_error()),
    }
}

/// Add the maintenance columns to `connection`'s marker table where they're missing: a marker
/// made before 0.1.0-beta.4. New markers have them from the start, so their shape never changes
/// under a connection that has already read them.
pub(crate) async fn add_columns(connection: &Connection) -> laravel::Result<()> {
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    for (column, definition) in COLUMNS {
        crate::provisioning::add_column_if_missing(connection, column, definition).await?;
    }
    #[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
    let _ = connection;
    Ok(())
}

/// The maintenance `connection`'s marker records, or `None` when it isn't down. A marker from
/// before 0.1.0-beta.4 that was never taken down has no maintenance columns: it isn't down.
pub(crate) async fn read(connection: &Connection) -> laravel::Result<Option<Maintenance>> {
    // The columns by name, not `*`: SQLx's SQLite statement cache keeps a `SELECT *`'s column
    // list from before a column was added.
    let row = connection
        .query(crate::schemas::sql(
            connection,
            if connection.driver() == laravel::db::Driver::Postgres {
                "SELECT maintenance_since, maintenance_message, maintenance_retry_after \
             FROM public.tenant_provisioning WHERE id = 1"
            } else {
                "SELECT maintenance_since, maintenance_message, maintenance_retry_after \
             FROM tenant_provisioning WHERE id = 1"
            },
        ))
        .select_one()
        .await;
    let row = match row {
        Ok(row) => row,
        Err(error) => {
            return if has_columns(connection).await? {
                Err(error)
            } else {
                Ok(None)
            };
        }
    };
    Ok(row.as_ref().and_then(from_row))
}

/// The maintenance a marker's or a restore's note's `row` records.
fn from_row(row: &laravel::db::Row) -> Option<Maintenance> {
    let since = row.try_get::<Option<String>>(SINCE).ok().flatten()?;
    Some(Maintenance {
        since: Some(since),
        message: row.try_get::<Option<String>>(MESSAGE).ok().flatten(),
        retry_after: row
            .try_get::<Option<i64>>(RETRY)
            .ok()
            .flatten()
            .and_then(|seconds| u64::try_from(seconds).ok()),
    })
}

/// Whether the marker table has the maintenance columns.
async fn has_columns(connection: &Connection) -> laravel::Result<bool> {
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    return crate::provisioning::has_column(connection, SINCE).await;
    #[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
    {
        let _ = connection;
        Ok(false)
    }
}

/// Put `tenant` into maintenance: see [the module](self). Its marker records `maintenance`, with
/// `since` set to now. A tenant already down is updated.
///
/// # Errors
///
/// [`TenancyError::RequiresDatabaseMode`] in single-database mode,
/// [`TenancyError::DatabaseIdentityMismatch`] when the tenant's database isn't its own, and the
/// errors of reaching and writing its database.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub async fn down(tenant: &crate::TenantEntry, maintenance: Maintenance) -> laravel::Result<()> {
    crate::provisioning::require_database_mode("tenants:down")?;
    let since = laravel::now().timestamp().to_string();
    let event = crate::lifecycle::TenantMaintenanceStarted {
        tenant: tenant.key().to_string(),
        message: maintenance.message.clone(),
        retry_after: maintenance.retry_after,
    };
    let mut noted = maintenance.clone();
    noted.since = Some(since.clone());
    let written = noted.clone();
    crate::provisioning::with_tenant_database(tenant, "tenants:down", move |connection| {
        Box::pin(async move { write(&connection, &written).await })
    })
    .await?;
    note_locally(tenant, Some(noted)).await?;
    crate::lifecycle::announce(event).await;
    Ok(())
}

/// Record `maintenance` (with its `since`) in the marker `connection` reaches. Also used by
/// `tenants:migrate-fresh` to carry a tenant's state to its new database.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub(crate) async fn write(
    connection: &Connection,
    maintenance: &Maintenance,
) -> laravel::Result<()> {
    add_columns(connection).await?;
    let since = maintenance
        .since
        .clone()
        .unwrap_or_else(|| laravel::now().timestamp().to_string());
    let retry = maintenance
        .retry_after
        .map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX));
    let sql = if connection.driver() == laravel::db::Driver::Postgres {
        "UPDATE public.tenant_provisioning SET maintenance_since = $1, maintenance_message = $2, \
         maintenance_retry_after = $3 WHERE id = 1"
    } else {
        "UPDATE tenant_provisioning SET maintenance_since = ?, maintenance_message = ?, \
         maintenance_retry_after = ? WHERE id = 1"
    };
    connection
        .query(crate::schemas::sql(connection, sql))
        .bind(since)
        .bind(maintenance.message.clone())
        .bind(retry)
        .statement()
        .await?;
    Ok(())
}

/// End the maintenance the marker `connection` reaches records. Returns whether there was any.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
async fn clear(connection: &Connection) -> laravel::Result<bool> {
    if read(connection).await?.is_none() {
        return Ok(false);
    }
    connection
        .query(crate::schemas::sql(
            connection,
            if connection.driver() == laravel::db::Driver::Postgres {
                "UPDATE public.tenant_provisioning SET maintenance_since = NULL WHERE id = 1"
            } else {
                "UPDATE tenant_provisioning SET maintenance_since = NULL WHERE id = 1"
            },
        ))
        .statement()
        .await?;
    Ok(true)
}

/// Make the marker `connection` reaches record `state`: down, or not. A restore gives the backup it
/// has loaded the state the tenant has, before it takes the place of the tenant's database.
#[cfg(any(feature = "postgres", feature = "sqlite"))]
pub(crate) async fn put(
    connection: &Connection,
    state: Option<&Maintenance>,
) -> laravel::Result<()> {
    match state {
        Some(maintenance) => write(connection, maintenance).await,
        None => clear(connection).await.map(drop),
    }
}

/// `state` as the SQL of its three columns' values, in the order of [`COLUMNS`], for statements
/// that a restore's lock session sends (MySQL).
#[cfg(feature = "mysql")]
pub(crate) fn values(state: Option<&Maintenance>) -> [String; 3] {
    let text = |text: Option<&str>| {
        text.map_or_else(
            || "NULL".to_owned(),
            |text| {
                // Hexadecimal digits, which nothing in the text can close.
                let hex = crate::tenant_users::definers::hex(text.as_bytes());
                format!("CONVERT(X'{hex}' USING utf8mb4)")
            },
        )
    };
    let Some(state) = state else {
        return [text(None), text(None), text(None)];
    };
    let since = state
        .since
        .clone()
        .unwrap_or_else(|| laravel::now().timestamp().to_string());
    [
        text(Some(&since)),
        text(state.message.as_deref()),
        state.retry_after.map_or_else(
            || "NULL".to_owned(),
            |seconds| i64::try_from(seconds).unwrap_or(i64::MAX).to_string(),
        ),
    ]
}

/// The state a restore noted in `table` (MySQL), quoted: `None` when it didn't get to its row.
#[cfg(feature = "mysql")]
pub(crate) async fn noted(
    connection: &Connection,
    table: &str,
) -> laravel::Result<Option<Option<Maintenance>>> {
    let row = connection
        .query(laravel::db::AssertSqlSafe(format!(
            "SELECT {SINCE}, {MESSAGE}, {RETRY} FROM {table} WHERE id = 1"
        )))
        .select_one()
        .await?;
    Ok(row.as_ref().map(from_row))
}

/// Bring `tenant` out of maintenance. Returns whether it was down.
///
/// # Errors
///
/// As [`down`].
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub async fn up(tenant: &crate::TenantEntry) -> laravel::Result<bool> {
    crate::provisioning::require_database_mode("tenants:up")?;
    let was = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let noted = std::sync::Arc::clone(&was);
    crate::provisioning::with_tenant_database(tenant, "tenants:up", move |connection| {
        Box::pin(async move {
            if clear(&connection).await? {
                noted.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        })
    })
    .await?;
    note_locally(tenant, None).await?;
    let was = was.load(std::sync::atomic::Ordering::SeqCst);
    if was {
        crate::lifecycle::announce(crate::lifecycle::TenantMaintenanceEnded {
            tenant: tenant.key().to_string(),
        })
        .await;
    }
    Ok(was)
}

/// `tenant`'s maintenance, read from its database, or `None` when it isn't down.
///
/// # Errors
///
/// As [`down`].
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub async fn status(tenant: &crate::TenantEntry) -> laravel::Result<Option<Maintenance>> {
    crate::provisioning::require_database_mode("maintenance::status")?;
    let found = std::sync::Arc::new(std::sync::Mutex::new(None));
    let noted = std::sync::Arc::clone(&found);
    crate::provisioning::with_tenant_database(tenant, "maintenance::status", move |connection| {
        Box::pin(async move {
            let maintenance = read(&connection).await?;
            *noted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = maintenance;
            Ok(())
        })
    })
    .await?;
    let maintenance = found
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    Ok(maintenance)
}
