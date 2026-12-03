//! Console commands for tenants, registered by
//! [`TenancyServiceProvider`](crate::TenancyServiceProvider).
//!
//! Each command reads tenants from the [`Tenants`] service, which the application registers. They
//! walk tenants one chunk at a time (`--chunk`, default 100) and one tenant at a time, continue
//! past a tenant's failure, print a summary, and exit with status 1 when any tenant failed.
//!
//! | Command | What it does |
//! |---|---|
//! | `tenants:list` | Each tenant's key, connection, database and whether the database exists |
//! | `tenants:migrate [--tenant=KEY]` | Run the [`TenantMigrations`] service's pending migrations |
//! | `tenants:migrate:status [--tenant=KEY]` | Each tenant migration's batch, or `Pending` |
//! | `tenants:mark-ready [--tenant=KEY]` | Mark fully migrated databases ready (for upgrades from beta.1 and beta.2) |
//! | `tenants:record-identity --tenant=KEY \| --all [--dry-run]` | Store existing databases' identities on tenant rows (for upgrades to beta.4); `--dry-run` prints what it would do |
//! | `tenants:create-database [--tenant=KEY] [--migrate]` | Create missing tenant databases, then optionally migrate |
//! | `tenants:drop-database --tenant=KEY --force` | Drop one tenant's database |
//! | `tenants:down [--tenant=KEY] [--message=TEXT] [--retry=SECONDS]` | Put tenants into maintenance |
//! | `tenants:up [--tenant=KEY]` | Bring tenants out of maintenance |
//! | `tenants:db-users [--tenant=KEY] [--rotate \| --discard-old]` | Create or rotate per-tenant MySQL users |
//! | `tenants:seed [--tenant=KEY] [--seeder=NAME] [--force]` | Run the registered tenant seeders |
//! | `tenants:migrate-fresh [--tenant=KEY] --force [--production] [--seed]` | Drop, recreate and migrate tenant databases |
//! | `tenants:doctor` | List tenant tables that also exist in the central database, and orphaned tenant databases; on PostgreSQL, warn when the tenant connections' role can manage the server |
//!
//! `tenants:create-database --migrate` is safe to run again after a partial failure: databases
//! that exist are skipped, and migrations that ran are skipped.

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

use laravel::console::{Console, clap, command};
use laravel::container::Inject;

use crate::config::with_config;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager};
use crate::migrations::{MigrationStatus, TenantMigrations};
use crate::{TenancyError, TenantEntry, TenantKey, Tenants};

/// The options every command that walks tenants shares.
#[derive(Debug, clap::Args)]
pub struct Selection {
    /// Only this tenant, by key.
    #[arg(long, value_name = "KEY")]
    tenant: Option<String>,
    /// How many tenants to read at a time.
    #[arg(long, value_name = "COUNT", default_value = "100")]
    chunk: NonZeroUsize,
}

/// Visits the selected tenants one chunk at a time.
enum Targets<'a> {
    /// One tenant by key, until it has been returned.
    Single {
        tenants: &'a Tenants,
        key: Option<TenantKey>,
    },
    /// Every tenant.
    All(crate::TenantWalk<'a>),
}

impl<'a> Targets<'a> {
    fn new(tenants: &'a Tenants, selection: &Selection) -> laravel::Result<Self> {
        Ok(match &selection.tenant {
            Some(key) => Self::Single {
                tenants,
                key: Some(TenantKey::parse(key)?),
            },
            None => Self::All(tenants.walk(selection.chunk)),
        })
    }

    async fn next_chunk(&mut self) -> laravel::Result<Option<Vec<TenantEntry>>> {
        match self {
            Self::Single { tenants, key } => {
                let Some(key) = key.take() else {
                    return Ok(None);
                };
                let entry = tenants.find(&key).await?.ok_or_else(|| {
                    TenancyError::TenantNotFound
                        .into_error()
                        .context(format!("tenant `{key}`"))
                })?;
                Ok(Some(vec![entry]))
            }
            Self::All(walk) => walk.next_chunk().await,
        }
    }
}

/// Counts tenants that succeeded and failed, and prints the summary.
#[derive(Default)]
struct Summary {
    succeeded: usize,
    failed: usize,
}

impl Summary {
    fn record(&mut self, console: &mut Console, key: &TenantKey, result: laravel::Result<String>) {
        match result {
            Ok(message) => {
                self.succeeded += 1;
                console.line(format!("{key}: {message}"));
            }
            Err(error) => {
                self.failed += 1;
                console.error(format!("{key}: failed: {error}"));
            }
        }
    }

    fn finish(self, console: &mut Console, verb: &str) -> u8 {
        let message = format!("{verb} {} tenants, {} failed.", self.succeeded, self.failed);
        if self.failed == 0 {
            console.success(message);
            0
        } else {
            console.error(message);
            1
        }
    }
}

/// Run `tenant`'s pending migrations through the provisioning code path, which marks it ready
/// when they finish, and describe what ran.
async fn migrate(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<String> {
    let report = crate::provisioning::provision(
        tenant,
        crate::provisioning::Steps {
            create: false,
            existing: crate::provisioning::Existing::Continue(
                crate::provisioning::IfReady::Migrate,
            ),
            migrate: true,
        },
        "tenants:migrate",
        Some(tenants),
    )
    .await?;
    Ok(if report.migrated.is_empty() {
        "nothing to migrate".to_owned()
    } else {
        format!("migrated {}", report.migrated.join(", "))
    })
}

/// Fail unless the application is in database-per-tenant mode. These commands create, migrate and
/// drop per-tenant databases; in single-database mode they would run tenant migrations on the
/// shared database or drop a `tenant_*` database that the mode never uses.
fn require_database_mode(command: &'static str) -> laravel::Result<()> {
    crate::provisioning::require_database_mode(command)
}

fn database_name(key: &TenantKey) -> laravel::Result<String> {
    with_config(|config| crate::driver::database_name(config, key))?
}

async fn tenant_migrations() -> laravel::Result<Arc<TenantMigrations>> {
    Ok(laravel::resolve::<TenantMigrations>().await?.into())
}

/// List tenants with their connection and database.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:list")]
pub struct ListTenants {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl ListTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let manager = AnyDatabaseManager::from_config()?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut rows = Vec::new();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let database = database_name(tenant.key())?;
                let exists = if manager.exists(&database).await? {
                    "yes"
                } else {
                    "no"
                };
                rows.push([
                    tenant.key().to_string(),
                    tenant.connection_name().to_owned(),
                    database,
                    exists.to_owned(),
                ]);
            }
        }

        if rows.is_empty() {
            console.info("No tenants.");
        } else {
            console.table(["Tenant", "Connection", "Database", "Exists"], rows);
        }
        Ok(0)
    }
}

/// Run pending tenant migrations, one tenant at a time.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:migrate")]
pub struct MigrateTenants {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl MigrateTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:migrate")?;
        // Fail early, before touching any tenant, when there's nothing to run.
        tenant_migrations().await?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = migrate(&tenant, &tenants).await;
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Migrated"))
    }
}

/// Mark existing tenant databases ready, for upgrades.
///
/// Gives each selected tenant's database a provisioning marker that says `ready`, with an
/// identity, after checking that every registered tenant migration is recorded as applied. Run
/// it once after upgrading from 0.1.0-beta.1 or beta.2, whose PostgreSQL tenants have no marker;
/// see UPGRADE.md. A tenant with pending or partially applied migrations is reported and left as
/// it is: run `tenants:migrate`, which marks it ready when it finishes.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:mark-ready")]
pub struct MarkTenantsReady {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl MarkTenantsReady {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:mark-ready")?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = Box::pin(crate::provisioning::mark_existing_ready(&tenant)).await;
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Marked"))
    }
}

/// Record the identity of each selected tenant's existing database on its row.
///
/// For applications that [track database identities](crate::Tenant::database_identity): after
/// upgrading to 0.1.0-beta.4, existing tenants have no identity stored, and requests for them are
/// refused with `DatabaseIdentityMismatch`. This reads each selected tenant's database marker and
/// stores its identity through the finder, for tenants with none stored and a ready database.
/// A tenant whose stored identity differs from its database's is reported and left alone.
///
/// **This adopts the database for the tenant.** A tenant created after its key's previous owner
/// left a database behind would adopt that database too, so name the tenants (`--tenant=KEY`) or
/// pass `--all` deliberately, after checking `tenants:doctor` for orphans.
///
/// Each tenant's line says what was done: the identity the marker already carried was recorded,
/// a new one was written to a marker that had none (expected once, on upgrading), the identity
/// was already recorded, or the tenant was refused and why. `--dry-run` prints the same plan and
/// changes nothing; it exits with 1 if any tenant would be refused.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:record-identity")]
pub struct RecordTenantIdentities {
    #[command(flatten)]
    selection: Selection,
    /// Every tenant. Required unless `--tenant` names one.
    #[arg(long)]
    all: bool,
    /// Print what would be done for each tenant, and change nothing.
    #[arg(long)]
    dry_run: bool,
}

#[command]
impl RecordTenantIdentities {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:record-identity")?;
        if self.selection.tenant.is_none() && !self.all {
            console.error("Name a tenant with --tenant=KEY, or pass --all.");
            return Ok(1);
        }
        if self.selection.tenant.is_some() && self.all {
            console.error("Pass --tenant=KEY or --all, not both.");
            return Ok(1);
        }
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        let mut refused = 0_usize;
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = Box::pin(crate::provisioning::record_identity(
                    &tenant,
                    &tenants,
                    self.dry_run,
                ))
                .await;
                if self.dry_run {
                    match result {
                        Ok(plan) => console.line(format!("{}: {plan}", tenant.key())),
                        Err(error) => {
                            refused += 1;
                            console.error(format!("{}: would refuse: {error}", tenant.key()));
                        }
                    }
                } else {
                    summary.record(console, tenant.key(), result);
                }
            }
        }
        if self.dry_run {
            let message =
                format!("Dry run: {refused} tenant(s) would be refused. Nothing was changed.");
            if refused == 0 {
                console.success(message);
                return Ok(0);
            }
            console.error(message);
            return Ok(1);
        }
        Ok(summary.finish(console, "Checked"))
    }
}

/// Put tenants into maintenance: every request gets `503` (`TenantInMaintenance`) before any
/// tenant code runs, and their queued jobs are released instead of run. Database-per-tenant mode
/// only; the state is kept in each tenant's database.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:down")]
pub struct TenantsDown {
    #[command(flatten)]
    selection: Selection,
    /// A message for operators, kept with the state and logged with the error.
    #[arg(long)]
    message: Option<String>,
    /// How many seconds clients should wait, and released jobs wait before they're tried again
    /// (60 when unset).
    #[arg(long, value_name = "SECONDS")]
    retry: Option<u64>,
}

#[command]
impl TenantsDown {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:down")?;
        let mut maintenance = crate::maintenance::Maintenance::new();
        maintenance.message.clone_from(&self.message);
        maintenance.retry_after = self.retry;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = Box::pin(crate::maintenance::down(&tenant, maintenance.clone()))
                    .await
                    .map(|()| "down for maintenance".to_owned());
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Took down"))
    }
}

/// Bring tenants out of maintenance.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:up")]
pub struct TenantsUp {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl TenantsUp {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:up")?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = Box::pin(crate::maintenance::up(&tenant))
                    .await
                    .map(|was| if was { "up" } else { "wasn't down" }.to_owned());
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Brought up"))
    }
}

/// Run the registered tenant seeders ([`TenantSeeders`](crate::seeders::TenantSeeders)) in each
/// selected tenant, inside its scope. In production it needs `--force`.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:seed")]
pub struct SeedTenants {
    #[command(flatten)]
    selection: Selection,
    /// Only this seeder, by the name it was registered with.
    #[arg(long, value_name = "NAME")]
    seeder: Option<String>,
    /// Run in production.
    #[arg(long)]
    force: bool,
}

#[command]
impl SeedTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        if laravel::config().app.env.is_production() && !self.force {
            console.error("Refusing to seed tenants in production without --force.");
            return Ok(1);
        }
        let seeders = laravel::resolve::<crate::seeders::TenantSeeders>()
            .await
            .map_err(|error| {
                laravel::Error::msg(format!(
                    "no TenantSeeders service is registered ({error}); register one with `app.instance(TenantSeeders::new().add(..))`"
                ))
            })?;
        // Fail before touching any tenant when the named seeder doesn't exist.
        seeders.select(self.seeder.as_deref())?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = seed(&tenant, &seeders, self.seeder.as_deref()).await;
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Seeded"))
    }
}

/// Run `seeders` (or the one named `only`) as `tenant`, and say which ran.
async fn seed(
    tenant: &TenantEntry,
    seeders: &crate::seeders::TenantSeeders,
    only: Option<&str>,
) -> laravel::Result<String> {
    let selected = seeders.select(only)?;
    let names: Vec<&str> = selected.iter().map(|(name, _)| *name).collect();
    tenant
        .run(async move {
            for (_, seeder) in selected {
                seeder().await?;
            }
            Ok(())
        })
        .await?;
    Ok(if names.is_empty() {
        "no seeders registered".to_owned()
    } else {
        format!("seeded {}", names.join(", "))
    })
}

/// Drop each selected tenant's database, create it again, run every tenant migration and mark
/// it ready, then optionally seed it. **Everything in the tenant's database is lost.**
///
/// It needs `--force`, runs only when `APP_ENV` is `local` or `testing` unless `--production` is
/// given, refuses the central and template connections' databases, and refuses a database whose
/// identity isn't the one stored for its tenant. Files on disks are kept. Database-per-tenant
/// mode only.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:migrate-fresh")]
pub struct MigrateFreshTenants {
    #[command(flatten)]
    selection: Selection,
    /// Confirm dropping every selected tenant's data. Nothing happens without it.
    #[arg(long)]
    force: bool,
    /// Allow it outside the `local` and `testing` environments.
    #[arg(long)]
    production: bool,
    /// Run the registered tenant seeders afterwards.
    #[arg(long)]
    seed: bool,
}

#[command]
impl MigrateFreshTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:migrate-fresh")?;
        if !self.force {
            console.error("Refusing to drop and recreate tenant databases without --force.");
            return Ok(1);
        }
        let environment = laravel::config().app.env.clone();
        let safe = matches!(
            environment,
            laravel::config::app::Environment::Local | laravel::config::app::Environment::Testing
        );
        if !safe && !self.production {
            console.error(format!(
                "Refusing to run in the `{environment}` environment without --production."
            ));
            return Ok(1);
        }
        let seeders = if self.seed {
            Some(laravel::resolve::<crate::seeders::TenantSeeders>().await?)
        } else {
            None
        };
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let mut result = Box::pin(fresh(&tenant, &tenants)).await;
                if let (Ok(done), Some(seeders)) = (&mut result, &seeders) {
                    // The tenant's stored identity changed: seed it as it's now stored.
                    let reloaded = tenants.find(tenant.key()).await;
                    match reloaded.and_then(|found| {
                        found.ok_or_else(|| TenancyError::TenantNotFound.into_error())
                    }) {
                        Ok(fresh_tenant) => match seed(&fresh_tenant, seeders, None).await {
                            Ok(seeded) => {
                                done.push_str("; ");
                                done.push_str(&seeded);
                            }
                            Err(error) => result = Err(error),
                        },
                        Err(error) => result = Err(error),
                    }
                }
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Refreshed"))
    }
}

/// Drop and recreate `tenant`'s database, then provision it.
async fn fresh(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = database_name(tenant.key())?;
    // By name, then as the server sees it.
    crate::protected::refuse(&config, &database).await?;
    // A tenant that is down stays down in its new database (R5-4).
    let kept = Arc::new(std::sync::Mutex::new(None));
    if AnyDatabaseManager::from_config()?.exists(&database).await? {
        // Only the tenant's own database: an orphan isn't wiped in its name.
        let noted = Arc::clone(&kept);
        crate::provisioning::with_tenant_database(
            tenant,
            "tenants:migrate-fresh",
            move |connection| {
                Box::pin(async move {
                    let maintenance = crate::maintenance::read(&connection).await?;
                    *noted
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = maintenance;
                    Ok(())
                })
            },
        )
        .await?;
        crate::provisioning::drop_database(
            tenant.key(),
            tenant.connection_name(),
            "tenants:migrate-fresh",
            Some(tenants),
            false,
        )
        .await?;
    }
    let maintenance = kept
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let report = crate::provisioning::provision_keeping(
        tenant,
        crate::provisioning::Steps {
            create: true,
            existing: crate::provisioning::Existing::Refuse,
            migrate: true,
        },
        "tenants:migrate-fresh",
        Some(tenants),
        maintenance,
    )
    .await?;
    Ok(if report.migrated.is_empty() {
        format!("recreated {}; nothing to migrate", report.database)
    } else {
        format!(
            "recreated {}; migrated {}",
            report.database,
            report.migrated.join(", ")
        )
    })
}

/// Per-tenant MySQL users (`mysql_tenant_users`): create a user for each selected tenant that has
/// none (tenants provisioned before the setting was on), or with `--rotate` give each user a new
/// password. After a rotation the previous password keeps working, so connections other
/// processes open meanwhile still log in, until `--discard-old` stops it.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:db-users")]
pub struct TenantDatabaseUsers {
    #[command(flatten)]
    selection: Selection,
    /// Give each user a new password, keeping the previous one working.
    #[arg(long)]
    rotate: bool,
    /// Stop each user's previous password working.
    #[arg(long, conflicts_with = "rotate")]
    discard_old: bool,
}

#[command]
impl TenantDatabaseUsers {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:db-users")?;
        let config = with_config(Clone::clone)?;
        if !crate::provisioning::uses_mysql_users(&config)? {
            console.error("`mysql_tenant_users` is off, or tenants aren't on MySQL.");
            return Ok(1);
        }
        let connections: Arc<crate::connections::TenantConnections> =
            laravel::resolve::<crate::connections::TenantConnections>()
                .await?
                .into();
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let key = tenant.key();
                let result = if self.rotate {
                    Box::pin(crate::mysql_users::rotate(key))
                        .await
                        .map(|()| "rotated its password".to_owned())
                } else if self.discard_old {
                    Box::pin(crate::mysql_users::discard_old(key))
                        .await
                        .map(|()| "discarded its previous password".to_owned())
                } else {
                    match database_name(key) {
                        Ok(database) => Box::pin(crate::mysql_users::create(key, &database))
                            .await
                            .map(|made| {
                                if made {
                                    "created its user"
                                } else {
                                    "has a user"
                                }
                                .to_owned()
                            }),
                        Err(error) => Err(error),
                    }
                };
                // Register it afresh in this process, with the current password.
                connections.forget(tenant.connection_name());
                summary.record(console, key, result);
            }
        }
        Ok(summary.finish(console, "Checked"))
    }
}

/// Show which tenant migrations have run, for each tenant.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:migrate:status")]
pub struct TenantMigrationStatus {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl TenantMigrationStatus {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:migrate:status")?;
        let migrations = tenant_migrations().await?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let statuses = Arc::new(Mutex::new(Vec::new()));
                let (recorded, migrations) = (Arc::clone(&statuses), Arc::clone(&migrations));
                let result = tenant
                    .run(async move {
                        let status = migrations
                            .status(&laravel::db::default_connection()?)
                            .await?;
                        *recorded.lock().unwrap_or_else(PoisonError::into_inner) = status;
                        Ok(())
                    })
                    .await;

                let statuses =
                    std::mem::take(&mut *statuses.lock().unwrap_or_else(PoisonError::into_inner));
                let pending = statuses.iter().filter(|status| status.is_pending()).count();
                let partial = statuses
                    .iter()
                    .filter(|status| status.partially_applied)
                    .count();
                summary.record(
                    console,
                    tenant.key(),
                    result.map(|()| {
                        if partial == 0 {
                            format!("{pending} pending")
                        } else {
                            format!("{pending} pending, {partial} partially applied")
                        }
                    }),
                );
                if !statuses.is_empty() {
                    console.table(["Migration", "Batch"], statuses.iter().map(status_row));
                }
            }
        }
        Ok(summary.finish(console, "Checked"))
    }
}

fn status_row(status: &MigrationStatus) -> [String; 2] {
    let batch = if status.partially_applied {
        "Partially applied".to_owned()
    } else {
        status
            .batch
            .map_or_else(|| "Pending".to_owned(), |batch| batch.to_string())
    };
    [status.name.to_owned(), batch]
}

/// Create tenant databases that don't exist yet, then optionally run tenant migrations.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:create-database")]
pub struct CreateTenantDatabases {
    #[command(flatten)]
    selection: Selection,
    /// Run tenant migrations after creating each database, or on databases that already exist.
    #[arg(long)]
    migrate: bool,
}

#[command]
impl CreateTenantDatabases {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:create-database")?;
        let mut targets = Targets::new(&tenants, &self.selection)?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let result = crate::provisioning::provision(
                    &tenant,
                    // Known tenants: their databases are theirs, ready or not.
                    crate::provisioning::Steps {
                        create: true,
                        existing: crate::provisioning::Existing::Continue(
                            crate::provisioning::IfReady::Migrate,
                        ),
                        migrate: self.migrate,
                    },
                    "tenants:create-database",
                    Some(&tenants),
                )
                .await
                .map(|report| {
                    let created = if report.created {
                        format!("created database {}", report.database)
                    } else {
                        format!("database {} exists", report.database)
                    };
                    if !self.migrate {
                        created
                    } else if report.migrated.is_empty() {
                        format!("{created}; nothing to migrate")
                    } else {
                        format!("{created}; migrated {}", report.migrated.join(", "))
                    }
                });
                summary.record(console, tenant.key(), result);
            }
        }
        Ok(summary.finish(console, "Prepared"))
    }
}

/// Drop one tenant's database.
///
/// The key must belong to a tenant the finder knows. To drop a prefixed database that no tenant
/// owns any more, pass `--orphan` instead. The central connection's database and the template
/// connection's database are never dropped.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:drop-database")]
pub struct DropTenantDatabase {
    /// The tenant whose database to drop.
    #[arg(long, value_name = "KEY")]
    tenant: String,
    /// Confirm dropping the database. Nothing is dropped without it.
    #[arg(long)]
    force: bool,
    /// Drop the database of a key that no tenant has any more. Refused for a known tenant.
    #[arg(long)]
    orphan: bool,
}

#[command]
impl DropTenantDatabase {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:drop-database")?;
        let key = TenantKey::parse(&self.tenant)?;
        let database = database_name(&key)?;
        if !self.force {
            console.error(format!("Refusing to drop {database} without --force."));
            return Ok(1);
        }
        let config = with_config(Clone::clone)?;
        let refuse_protected = |console: &mut Console| {
            console.error(format!(
                "Refusing to drop {database}: it's the central or template connection's database."
            ));
            1
        };
        // By name first, before anything reaches a server.
        if Box::pin(crate::protected::is_protected(&config, &database, false)).await? {
            return Ok(refuse_protected(console));
        }

        let tenant = tenants.find(&key).await?;
        let connection = match (&tenant, self.orphan) {
            (Some(tenant), false) => tenant.connection_name().to_owned(),
            (None, true) => format!("tenant_{key}"),
            (None, false) => {
                console.error(format!(
                    "No tenant has the key {key}, so {database} wasn't dropped. Pass --orphan to drop an orphaned database."
                ));
                return Ok(1);
            }
            (Some(_), true) => {
                console.error(format!(
                    "{key} is a tenant, so {database} isn't an orphan. Drop it without --orphan."
                ));
                return Ok(1);
            }
        };
        // Then as the server or the file system sees it.
        crate::protected::central_known(&config)?;
        if Box::pin(crate::protected::is_protected(&config, &database, true)).await? {
            return Ok(refuse_protected(console));
        }

        // An orphan has no row whose identity to clear.
        let owner = tenant.is_some().then_some(&*tenants);
        let report =
            crate::provisioning::deprovision(&key, &connection, "tenants:drop-database", owner)
                .await?;
        if report.dropped {
            console.success(format!("{key}: {report}"));
        } else {
            console.info(format!("{key}: {report}."));
        }
        Ok(0)
    }
}

/// Check for tenant tables that also exist in the central database, and for orphaned tenant
/// databases.
///
/// A tenant table (a model declared with `tenant_model!` or `belongs_to_tenant!`, or a table in
/// `TenancyConfig::tenant_tables`) with the same name in the central database is where a query
/// that lost its tenant scope would silently read or write central rows. The command lists each
/// one and says whether it's in `shared_tables`.
///
/// In database-per-tenant mode it also lists **orphaned databases**: every database under the
/// tenant prefix (on SQLite, every file in the directory) whose key has no tenant the
/// [`Tenants`] finder knows. Unless tenants [store their database
/// identity](crate::Tenant::database_identity), such a database is served to the next tenant
/// created with that key; with it, it's refused, but still takes up the key. Without a
/// [`Tenants`] service the orphan check is skipped with a warning.
///
/// On PostgreSQL in database-per-tenant mode it also warns, without failing, when the role tenant
/// connections log in as is a superuser, has `CREATEDB` or `CREATEROLE`, or owns the central
/// database: see the PostgreSQL database page, "What a tenant connection's role can do".
///
/// It exits with status 1 if any table isn't in `shared_tables` or any orphan is found.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:doctor")]
pub struct Doctor;

#[command]
impl Doctor {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let (mut tables, shared, central) = with_config(|config| {
            let tables: Vec<String> = crate::models::registered_tenant_tables()
                .chain(
                    config
                        .tenant_tables
                        .iter()
                        .map(|table| table.to_ascii_lowercase()),
                )
                .collect();
            let shared: Vec<String> = config
                .shared_tables
                .iter()
                .map(|table| table.to_ascii_lowercase())
                .collect();
            let central = crate::driver::central_connection_name(config);
            (tables, shared, central)
        })?;
        tables.sort();
        tables.dedup();

        let connection = laravel::db::connection(&central)?;
        let mut rows = Vec::new();
        let mut unshared = 0;
        for table in &tables {
            // Match names as the guards do, ignoring case, so a central table created as
            // `"Notes"` is found for a declared `notes`. Only schemas on the search path count,
            // as for an unqualified name in a query.
            let found = central_table_matches(&connection, table).await?;
            let Some(found) = found else {
                continue;
            };
            let unquoted = found.trim_matches(|c| c == '"' || c == '`');
            let is_shared = shared.contains(table);
            if !is_shared {
                unshared += 1;
            }
            let advice = if is_shared {
                "listed in shared_tables: reach it from tenant code only through tenancy::central"
            } else {
                "rename one of the tables, or list it in shared_tables if both are intended"
            };
            rows.push([
                if unquoted == *table {
                    table.clone()
                } else {
                    format!("{table} (central: {found})")
                },
                if is_shared { "yes" } else { "no" }.to_owned(),
                advice.to_owned(),
            ]);
        }

        let mut failed = false;
        if rows.is_empty() {
            console.success(format!(
                "No tenant table also exists in the central database (connection `{central}`)."
            ));
        } else {
            console.table(
                ["Tenant table in central database", "Shared", "Advice"],
                rows,
            );
            if unshared == 0 {
                console.warn("Every same-named table is listed in shared_tables.");
            } else {
                console.error(format!(
                    "{unshared} tenant table(s) also exist in the central database and aren't in shared_tables."
                ));
                failed = true;
            }
        }

        if with_config(|config| config.mode == crate::Mode::Database)? {
            failed |= Box::pin(report_orphans(console)).await?;
            // A warning, not a failure, in 0.1.0-beta.6.
            #[cfg(feature = "postgres")]
            if let Some(warning) =
                crate::driver::postgres_role_warning(&with_config(Clone::clone)?).await?
            {
                console.warn(format!("Warning: {warning}"));
            }
        }
        Ok(u8::from(failed))
    }
}

/// In database-per-tenant mode: list databases under the tenant prefix whose key has no tenant.
/// Returns whether any was found.
async fn report_orphans(console: &mut Console) -> laravel::Result<bool> {
    let tenants = match laravel::container::resolve::<Tenants>().await {
        Ok(tenants) => tenants,
        Err(error) => {
            console.warn(format!(
                "Orphaned databases weren't checked: no Tenants service ({error})."
            ));
            return Ok(false);
        }
    };
    let manager = AnyDatabaseManager::from_config()?;
    let prefix = manager.prefix().unwrap_or_default().to_owned();
    let mut orphans = Vec::new();
    let mut unrecorded = Vec::new();
    let mut credentials = Vec::new();
    let check_credentials = with_config(crate::provisioning::uses_mysql_users)??;
    for database in manager.prefixed_databases().await? {
        let rest = database.get(prefix.len()..).unwrap_or_default();
        let (key, owned) = match TenantKey::parse(rest) {
            Ok(key) => {
                let tenant = tenants.find(&key).await?;
                if tenant.as_ref().is_some_and(|tenant| {
                    *tenant.database_identity() == crate::StoredIdentity::NotStored
                }) {
                    unrecorded.push([database.clone(), key.to_string()]);
                }
                if tenant.is_some()
                    && check_credentials
                    && let Some(problem) =
                        Box::pin(crate::mysql_users::credential_problem(&key, &database)).await
                {
                    credentials.push([key.to_string(), problem]);
                }
                (key.to_string(), tenant.is_some())
            }
            // Not a key any tenant could have, so no tenant owns it.
            Err(_) => (rest.to_owned(), false),
        };
        if !owned {
            orphans.push([
                database,
                key.clone(),
                format!(
                    "no tenant has this key; a new tenant created with it is refused this database if tenants store their database identity, and served it otherwise: check its data, then `tenants:drop-database --tenant={key} --orphan --force`"
                ),
            ]);
        }
    }

    let mut failed = report_unrecorded(console, unrecorded);
    failed |= report_credentials(console, credentials);
    failed |= Box::pin(report_leftover_mysql_users(console, &manager)).await?;
    if orphans.is_empty() {
        console.success(format!("No orphaned database under the prefix `{prefix}`."));
        return Ok(failed);
    }
    let count = orphans.len();
    console.table(["Orphaned database", "Key", "Advice"], orphans);
    console.error(format!(
        "{count} database(s) under the prefix `{prefix}` belong to no tenant."
    ));
    Ok(true)
}

/// With per-tenant MySQL users: list tenants whose MySQL credential is missing or empty, or
/// whose account accepts an empty password. Returns whether any was found.
fn report_credentials(console: &mut Console, problems: Vec<[String; 2]>) -> bool {
    if problems.is_empty() {
        return false;
    }
    let count = problems.len();
    let rows = problems.into_iter().map(|[key, problem]| {
        let advice = if problem.starts_with("no MySQL user") {
            format!("`tenants:db-users --tenant={key}` creates one")
        } else if problem.starts_with("its stored credentials can't be read") {
            "restore the application key they were encrypted with (`APP_PREVIOUS_KEYS`), then check again".to_owned()
        } else {
            format!(
                "`tenants:db-users --rotate --tenant={key}`: with no working password to keep, the account gets only the new one"
            )
        };
        [key, problem, advice]
    });
    console.table(["Tenant", "MySQL credential", "Advice"], rows);
    console.error(format!(
        "{count} tenant(s) have an empty or missing MySQL credential."
    ));
    true
}

/// With per-tenant MySQL users: list credentials rows whose tenant database is gone, the
/// accounts a deprovisioning couldn't drop. Returns whether any was found.
async fn report_leftover_mysql_users(
    console: &mut Console,
    manager: &AnyDatabaseManager,
) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    if !crate::provisioning::uses_mysql_users(&config)? {
        return Ok(false);
    }
    let mut left = Vec::new();
    for (key, username) in crate::mysql_users::listed().await? {
        let gone = match TenantKey::parse(&key) {
            Ok(parsed) => !manager.exists(&database_name(&parsed)?).await?,
            Err(_) => true,
        };
        if gone {
            left.push([
                username,
                key.clone(),
                format!(
                    "its database is gone: drop the account with `tenants:drop-database --tenant={key} --force` (add `--orphan` if no tenant has the key)"
                ),
            ]);
        }
    }
    if left.is_empty() {
        return Ok(false);
    }
    let count = left.len();
    console.table(["Leftover MySQL account", "Tenant", "Advice"], left);
    console.error(format!(
        "{count} MySQL account(s) outlived their tenant database."
    ));
    Ok(true)
}

/// List tenants that track database identities, have none recorded, and have a database: what
/// an upgrade to 0.1.0-beta.4 leaves until `tenants:record-identity` runs, or a tenant whose
/// provisioning hasn't stored its identity yet. Returns whether any was found.
fn report_unrecorded(console: &mut Console, unrecorded: Vec<[String; 2]>) -> bool {
    if unrecorded.is_empty() {
        return false;
    }
    let count = unrecorded.len();
    let rows = unrecorded.into_iter().map(|[database, key]| {
        [
            database,
            key.clone(),
            format!(
                "requests are refused until it's recorded: if the database is this tenant's, `tenants:record-identity --tenant={key}`"
            ),
        ]
    });
    console.table(
        ["Database without a recorded identity", "Tenant", "Advice"],
        rows,
    );
    console.error(format!(
        "{count} tenant(s) have a database but no database identity recorded."
    ));
    true
}

/// The central database's tables (and views) whose name matches `table` ignoring case, joined
/// with `, `, or `None`. Matched as the guards match, so a central `"Notes"` is found for a
/// declared `notes`. On PostgreSQL only schemas on the search path count, as for an unqualified
/// name in a query; on MySQL, the connection's database; on SQLite, the `main` database.
async fn central_table_matches(
    connection: &laravel::db::AnyConnection,
    table: &str,
) -> laravel::Result<Option<String>> {
    use laravel::db::Driver;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "SELECT string_agg(quote_ident(c.relname), ', ' ORDER BY c.relname) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE lower(c.relname) = lower($1) \
             AND n.nspname = ANY (current_schemas(false)) \
             AND c.relkind IN ('r', 'p', 'v', 'm', 'f')"
        }
        Driver::MySql | Driver::MariaDb => {
            "SELECT GROUP_CONCAT(CONCAT('`', TABLE_NAME, '`') ORDER BY TABLE_NAME SEPARATOR ', ') \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND LOWER(TABLE_NAME) = LOWER(?)"
        }
        Driver::Sqlite => {
            "SELECT group_concat('\"' || name || '\"', ', ') FROM (SELECT name FROM sqlite_master \
             WHERE type IN ('table', 'view') AND lower(name) = lower(?) ORDER BY name)"
        }
    };
    Ok(connection
        .query(sql)
        .bind(table)
        .scalar::<Option<String>>()
        .await?
        .flatten())
}
