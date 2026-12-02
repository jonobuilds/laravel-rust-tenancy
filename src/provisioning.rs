//! Provisioning tenants: creating a tenant's database, migrating it, and marking it ready.
//!
//! # How the package knows a tenant is ready
//!
//! Each tenant database has a one-row `tenant_provisioning` table. [`Tenants::provision`] writes
//! `provisioning` to it straight after creating the database, runs the tenant migrations, and
//! writes `ready` last, all while holding the tenant's migration lock. A request reads the marker
//! only when it registers the tenant's connection, which happens once per tenant per process
//! (until the connection is evicted), so a ready tenant costs no query per request.
//!
//! A new registration for a request needs, in order: the database to exist (a central query, or
//! for SQLite a file check), the connection to reach it, and the marker to say `ready`.
//! Otherwise the request fails with [`TenancyError::TenantNotReady`], `503` by default
//! ([`TenancyConfig::not_ready_status`](crate::TenancyConfig::not_ready_status)), before any
//! scope is entered: it never falls through to the central database or another tenant. Inside
//! the process that is provisioning, a connection provisioning registered stays not ready
//! until provisioning finishes, so a concurrent request there can't reuse it early.
//!
//! A database with no marker but a `tenant_migrations` table counts as ready: that's a tenant
//! provisioned before 0.1.0-beta.3. A database with neither isn't. [`mark_ready`] marks a
//! database made some other way, such as restored from a backup.
//!
//! [`Tenants::provision`]: crate::Tenants::provision

use std::sync::{Arc, Mutex, PoisonError};

use laravel::container::Inject;
use laravel::db::{AnyConnection, Driver};
use laravel::queue::{Attempt, job};

use crate::config::with_config;
use crate::connections::TenantConnections;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::migrations::TenantMigrations;
use crate::migrations::lock::Lock;
use crate::{Mode, TenancyError, TenantEntry, TenantKey, Tenants, tenancy};

/// The marker table in each tenant database.
pub const TABLE: &str = "tenant_provisioning";

/// What a tenant database's marker says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// Provisioned: the marker says `ready`, or there's no marker but there are tenant
    /// migrations (a tenant from before the marker existed).
    Ready,
    /// The marker says provisioning started and hasn't finished.
    Provisioning,
    /// Neither a marker nor tenant migrations.
    Unprovisioned,
}

/// What the current database's marker says.
pub(crate) async fn readiness(connection: &AnyConnection) -> laravel::Result<Readiness> {
    let driver = connection.driver();
    if table_exists(connection, driver, TABLE).await? {
        let status = connection
            .query("SELECT status FROM tenant_provisioning WHERE id = 1")
            .scalar::<String>()
            .await?;
        return Ok(if status.as_deref() == Some("ready") {
            Readiness::Ready
        } else {
            Readiness::Provisioning
        });
    }
    Ok(
        if table_exists(connection, driver, crate::migrations::TABLE).await? {
            Readiness::Ready
        } else {
            Readiness::Unprovisioned
        },
    )
}

async fn table_exists(
    connection: &AnyConnection,
    driver: Driver,
    table: &'static str,
) -> laravel::Result<bool> {
    let sql = match driver {
        Driver::Postgres => {
            "SELECT CAST(count(*) AS BIGINT) FROM pg_catalog.pg_class WHERE oid = to_regclass($1)"
        }
        Driver::MySql | Driver::MariaDb => {
            "SELECT COUNT(*) FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?"
        }
        Driver::Sqlite => "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    };
    Ok(connection
        .query(sql)
        .bind(table)
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
        > 0)
}

async fn create_table(connection: &AnyConnection) -> laravel::Result<()> {
    let sql = match connection.driver() {
        Driver::Postgres => {
            "CREATE TABLE IF NOT EXISTS tenant_provisioning (\
             id INTEGER PRIMARY KEY CHECK (id = 1), \
             status VARCHAR(16) NOT NULL, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now())"
        }
        Driver::MySql | Driver::MariaDb => {
            "CREATE TABLE IF NOT EXISTS tenant_provisioning (\
             id INT PRIMARY KEY CHECK (id = 1), \
             status VARCHAR(16) NOT NULL, \
             updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)"
        }
        Driver::Sqlite => {
            "CREATE TABLE IF NOT EXISTS tenant_provisioning (\
             id INTEGER PRIMARY KEY CHECK (id = 1), \
             status TEXT NOT NULL, \
             updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP)"
        }
    };
    connection.query(sql).statement().await?;
    Ok(())
}

/// Write `provisioning` unless the database already has a marker: provisioning never makes a
/// ready tenant unready.
async fn mark_provisioning(connection: &AnyConnection) -> laravel::Result<()> {
    create_table(connection).await?;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'provisioning') \
             ON CONFLICT (id) DO NOTHING"
        }
        Driver::MySql | Driver::MariaDb => {
            "INSERT IGNORE INTO tenant_provisioning (id, status) VALUES (1, 'provisioning')"
        }
        Driver::Sqlite => {
            "INSERT OR IGNORE INTO tenant_provisioning (id, status) VALUES (1, 'provisioning')"
        }
    };
    connection.query(sql).statement().await?;
    Ok(())
}

/// Mark the database `connection` reaches as provisioned, so requests may use it.
///
/// [`Tenants::provision`](crate::Tenants::provision) does this itself. Call it for a tenant
/// database made another way, such as restored from a backup, once it's complete. Run it on the
/// tenant's own database, outside any tenant scope, for example on a connection from
/// `laravel::db::manager().connect(..)`.
///
/// # Errors
///
/// Returns an error when the marker table can't be created or written.
///
/// ```no_run
/// # async fn example(restored: laravel::db::AnyConnection) -> laravel::Result<()> {
/// laravel_rust_tenancy::provisioning::mark_ready(&restored).await?;
/// # Ok(()) }
/// ```
pub async fn mark_ready(connection: &AnyConnection) -> laravel::Result<()> {
    create_table(connection).await?;
    write_ready(connection).await
}

/// Write `ready` to an existing marker table.
async fn write_ready(connection: &AnyConnection) -> laravel::Result<()> {
    let sql = match connection.driver() {
        Driver::Postgres => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON CONFLICT (id) DO UPDATE SET status = 'ready', updated_at = now()"
        }
        Driver::MySql | Driver::MariaDb => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON DUPLICATE KEY UPDATE status = 'ready', updated_at = CURRENT_TIMESTAMP"
        }
        Driver::Sqlite => {
            "INSERT INTO tenant_provisioning (id, status) VALUES (1, 'ready') \
             ON CONFLICT (id) DO UPDATE SET status = 'ready', updated_at = CURRENT_TIMESTAMP"
        }
    };
    connection.query(sql).statement().await?;
    Ok(())
}

/// What [`Tenants::provision`](crate::Tenants::provision) did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProvisionReport {
    /// The tenant database's name.
    pub database: String,
    /// Whether this call created the database. Always `true` from
    /// [`Tenants::provision`](crate::Tenants::provision); from
    /// [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) and the commands,
    /// `false` when it already existed, including when a concurrent call created it first.
    pub created: bool,
    /// The tenant migrations this call ran, in order.
    pub migrated: Vec<&'static str>,
    /// Whether the tenant is marked ready. `false` only when the call didn't migrate.
    pub ready: bool,
}

impl std::fmt::Display for ProvisionReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.created {
            write!(f, "created database {}", self.database)?;
        } else {
            write!(f, "database {} exists", self.database)?;
        }
        if self.ready {
            if self.migrated.is_empty() {
                f.write_str("; nothing to migrate")
            } else {
                write!(f, "; migrated {}", self.migrated.join(", "))
            }
        } else {
            f.write_str("; not migrated, so not ready")
        }
    }
}

/// What [`Tenants::deprovision`](crate::Tenants::deprovision) did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeprovisionReport {
    /// The tenant database's name.
    pub database: String,
    /// Whether this call dropped it. `false` when it didn't exist.
    pub dropped: bool,
}

impl std::fmt::Display for DeprovisionReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.dropped {
            write!(f, "dropped database {}", self.database)
        } else {
            write!(f, "database {} doesn't exist", self.database)
        }
    }
}

/// What [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) does with a
/// database that is already marked ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IfReady {
    /// Fail with [`TenancyError::AlreadyProvisioned`]: the caller expected a tenant whose
    /// provisioning hadn't finished, and a ready database may belong to someone else.
    Refuse,
    /// Run its pending migrations, as `tenants:migrate` does for known tenants.
    Migrate,
}

/// What a provisioning run does with a database that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Existing {
    /// Fail with [`TenancyError::DatabaseExists`]: a new tenant never adopts a database.
    Refuse,
    /// Carry on with it, unless it's already ready and `IfReady::Refuse`.
    Continue(IfReady),
}

/// What a provisioning run does.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Steps {
    /// Create the database when it's missing. Without it, a missing database is an error.
    pub(crate) create: bool,
    /// What to do when the database exists.
    pub(crate) existing: Existing,
    /// Run the tenant migrations and mark the tenant ready.
    pub(crate) migrate: bool,
}

/// Fail unless the application is in database-per-tenant mode.
pub(crate) fn require_database_mode(operation: &'static str) -> laravel::Result<()> {
    let mode = with_config(|config| config.mode)?;
    if mode == Mode::Database {
        Ok(())
    } else {
        Err(TenancyError::RequiresDatabaseMode {
            command: operation,
            mode,
        }
        .into_error())
    }
}

/// Create `database`, which must not exist. Fails with [`TenancyError::DatabaseExists`] when it
/// does, including when a concurrent call created it first.
async fn create_new(manager: &AnyDatabaseManager, database: &str) -> laravel::Result<()> {
    let exists = || {
        TenancyError::DatabaseExists {
            database: database.to_owned(),
        }
        .into_error()
    };
    if manager.exists(database).await? {
        return Err(exists());
    }
    match manager.create(database).await {
        Ok(()) => Ok(()),
        Err(_) if manager.exists(database).await.unwrap_or(false) => Err(exists()),
        Err(error) => Err(error),
    }
}

/// Create `database` unless it exists. A concurrent creation by someone else counts as existing.
async fn ensure_database(manager: &AnyDatabaseManager, database: &str) -> laravel::Result<bool> {
    if manager.exists(database).await? {
        return Ok(false);
    }
    match manager.create(database).await {
        Ok(()) => Ok(true),
        Err(error) => {
            if manager.exists(database).await.unwrap_or(false) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// Provision `tenant`: see [`Tenants::provision`](crate::Tenants::provision).
pub(crate) async fn provision(
    tenant: &TenantEntry,
    steps: Steps,
    operation: &'static str,
) -> laravel::Result<ProvisionReport> {
    require_database_mode(operation)?;
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, tenant.key())?;
    Box::pin(crate::protected::refuse(&config, &database)).await?;
    let manager = AnyDatabaseManager::from_config()?;
    let created = if steps.existing == Existing::Refuse {
        create_new(&manager, &database).await?;
        true
    } else if steps.create {
        ensure_database(&manager, &database).await?
    } else {
        if !manager.exists(&database).await? {
            return Err(laravel::Error::msg(format!(
                "the database {database} doesn't exist; create it with `tenants:create-database`"
            )));
        }
        false
    };

    let migrations = if steps.migrate {
        laravel::resolve::<TenantMigrations>()
            .await
            .ok()
            .map(Arc::<TenantMigrations>::from)
    } else {
        None
    };
    let ran = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&ran);
    let migrate = steps.migrate;
    let refuse_ready = steps.existing == Existing::Continue(IfReady::Refuse) && !created;
    let checked = database.clone();
    let result = tenant
        .run_provisioning(Box::pin(async move {
            let connection = laravel::db::default_connection()?.outside_transaction();
            let lock = Lock::acquire(&connection).await?;
            let outcome = async {
                if refuse_ready && readiness(&connection).await? == Readiness::Ready {
                    return Err(TenancyError::AlreadyProvisioned { database: checked }.into_error());
                }
                mark_provisioning(&connection).await?;
                if let Some(migrations) = &migrations {
                    let applied = migrations.run_pending(&connection, &mut |_| {}).await?;
                    recorded
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend(applied);
                }
                if migrate {
                    write_ready(&connection).await?;
                }
                Ok::<_, laravel::Error>(())
            }
            .await;
            let released = lock.release().await;
            outcome?;
            released
        }))
        .await;

    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    match result {
        Ok(()) => {
            if migrate {
                connections.mark_ready(tenant.connection_name());
            }
            let migrated = std::mem::take(&mut *ran.lock().unwrap_or_else(PoisonError::into_inner));
            Ok(ProvisionReport {
                database,
                created,
                migrated,
                ready: migrate,
            })
        }
        Err(error) => {
            connections.forget_unready(tenant.connection_name());
            Err(error)
        }
    }
}

/// Deprovision the tenant `key` with connection `connection`: see
/// [`Tenants::deprovision`](crate::Tenants::deprovision).
pub(crate) async fn deprovision(
    key: &TenantKey,
    connection: &str,
    operation: &'static str,
) -> laravel::Result<DeprovisionReport> {
    require_database_mode(operation)?;
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    Box::pin(crate::protected::refuse(&config, &database)).await?;
    let manager = AnyDatabaseManager::from_config()?;

    // Close this process's pools for the tenant first. A request that registers the connection
    // again before the drop is forgotten again after it, so later requests find the database
    // missing and get `TenantNotReady`.
    let connections: Arc<TenantConnections> = laravel::resolve::<TenantConnections>().await?.into();
    connections.forget(connection);
    let dropped = if manager.exists(&database).await? {
        manager.drop(&database).await?;
        true
    } else {
        false
    };
    connections.forget(connection);
    Ok(DeprovisionReport { database, dropped })
}

/// A queued job that provisions a tenant, for applications that provision after signup.
///
/// It carries only the tenant's key, runs centrally, loads the tenant with the [`Tenants`]
/// service, and calls [`Tenants::resume_provisioning`](crate::Tenants::resume_provisioning) with
/// [`IfReady::Refuse`]. When the tenant's row is gone it **fails for good**, without retries; any
/// other error is retried as the queue is configured. A retry after a partial failure carries
/// on; a database that is already marked ready (one left behind by an earlier tenant with the
/// key) is refused with [`TenancyError::AlreadyProvisioned`], never adopted.
///
/// ```no_run
/// use laravel_rust_tenancy::provisioning::ProvisionTenant;
/// use laravel_rust_tenancy::TenantKey;
///
/// # async fn signup() -> laravel::Result<()> {
/// let key = TenantKey::parse("acme")?;
/// // After inserting the tenant's row:
/// ProvisionTenant::new(&key).dispatch().await?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, laravel::queue::Queueable)]
pub struct ProvisionTenant {
    tenant: String,
}

impl ProvisionTenant {
    /// A job that provisions the tenant `key`.
    #[must_use]
    pub fn new(key: &TenantKey) -> Self {
        Self {
            tenant: key.to_string(),
        }
    }

    /// The tenant's key.
    #[must_use]
    pub fn tenant(&self) -> &str {
        &self.tenant
    }
}

#[job(name = "tenancy.provision_tenant")]
impl ProvisionTenant {
    async fn handle(self, tenants: Inject<Tenants>, attempt: &Attempt) -> laravel::Result<()> {
        // Boxed: provisioning's future is large.
        tenancy::central(Box::pin(async {
            let key = match TenantKey::parse(&self.tenant) {
                Ok(key) => key,
                Err(error) => {
                    attempt.fail(error);
                    return Ok(());
                }
            };
            let Some(tenant) = tenants.find(&key).await? else {
                attempt.fail(
                    TenancyError::TenantNotFound
                        .into_error()
                        .context(format!("tenant `{key}` has no row to provision")),
                );
                return Ok(());
            };
            provision(
                &tenant,
                Steps {
                    create: true,
                    existing: Existing::Continue(IfReady::Refuse),
                    migrate: true,
                },
                "ProvisionTenant",
            )
            .await
            .map(drop)
        }))
        .await
    }
}
