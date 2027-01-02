//! Console commands for tenants, registered by
//! [`TenancyServiceProvider`](crate::TenancyServiceProvider).
//!
//! Each command reads tenants from the [`Tenants`] service, which the application registers. They
//! walk tenants one chunk at a time (`--chunk`, default 100) and one tenant at a time, continue
//! past a tenant's failure, print a summary, and exit with status 1 when any tenant failed.
//!
//! | Command | What it does |
//! |---|---|
//! | `tenants:list [--json]` | Each tenant's key, connection, database and whether the database exists |
//! | `tenants:usage [--disk=NAME]... [--json]` | Each tenant's database size and its files on the disks named |
//! | `tenants:migrate [--concurrency=COUNT]` | Run the [`TenantMigrations`] service's pending migrations |
//! | `tenants:migrate --rolling [--canary=COUNT \| --canary-tenant=KEY...] [--batch=COUNT] [--batch-pause=SECONDS]` | Start a [rolling migration](crate::rolling): a canary batch, then the rest in batches, as a durable workflow run |
//! | `tenants:migrate --status [--json] \| --pause \| --resume \| --cancel \| --retry-failed` | Follow, pause, resume or cancel the rolling migration, or retry its failed tenants |
//! | `make:tenant-migration NAME [--create=TABLE \| --table=TABLE]` | Write a tenant migration: see [`MakeTenantMigration`] |
//! | `tenants:migrate:status [--tenant=KEY]` | Each tenant migration's batch, or `Pending` |
//! | `tenants:mark-ready [--tenant=KEY]` | Mark fully migrated databases ready (for upgrades from beta.1 and beta.2) |
//! | `tenants:record-identity --tenant=KEY \| --all [--dry-run]` | Store existing databases' identities on tenant rows (for upgrades to beta.4); `--dry-run` prints what it would do |
//! | `tenants:create-database [--tenant=KEY] [--migrate]` | Create missing tenant databases, then optionally migrate |
//! | `tenants:drop-database --tenant=KEY --force` | Drop one tenant's database |
//! | `tenants:drop-databases --force` | Drop every tenant's database, before `migrate:fresh` |
//! | `migrate:fresh [--keep-tenants]` | With [`migrate_fresh_drops_tenants`](crate::TenancyConfig::migrate_fresh_drops_tenants), in the framework's place: see [`MigrateFresh`] |
//! | `tenants:down [--tenant=KEY] [--message=TEXT] [--retry=SECONDS]` | Put tenants into maintenance |
//! | `tenants:up [--tenant=KEY]` | Bring tenants out of maintenance |
//! | `tenants:db-users [--tenant=KEY] [--rotate [--repair] \| --discard-old] [--dry-run]` | Create, repair or rotate per-tenant database accounts |
//! | `tenants:seed [--tenant=KEY] [--seeder=NAME] [--force]` | Run the registered tenant seeders |
//! | `tenants:migrate-fresh [--tenant=KEY] --force [--production] [--seed]` | Drop, recreate and migrate tenant databases |
//! | `tenants:pending-create COUNT \| --fill` | Make pending tenant databases ahead of time |
//! | `tenants:pending-clear [--stale=MINUTES] [--unrecorded]` | Drop pending tenant databases |
//! | `tenants:pending-list` | Pending tenant databases by state |
//! | `tenants:doctor` | List tenant tables that also exist in the central database, and orphaned tenant databases; on PostgreSQL, warn when the tenant connections' role can manage the server |
//!
//! Commands that walk tenants take [`Selection`]'s options: `--tenant=KEY` or `--skip-tenant=KEY`,
//! each repeatable, and `--chunk`.
//!
//! `tenants:create-database --migrate` is safe to run again after a partial failure: databases
//! that exist are skipped, and migrations that ran are skipped.

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;

use crate::config::with_config;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager};
pub use crate::fresh::MigrateFresh;
pub use crate::make::MakeTenantMigration;
use crate::migrations::{MigrationStatus, TenantMigrations};
pub use crate::selection::Selection;
use crate::selection::Targets;
use crate::{Mode, TenancyError, TenantEntry, TenantKey, Tenants};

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
pub(crate) async fn migrate(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<String> {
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

/// [`migrate`] with the tenant's key, for running several at once.
async fn migrate_one(
    tenant: TenantEntry,
    tenants: &Tenants,
) -> (TenantKey, laravel::Result<String>) {
    let result = Box::pin(migrate(&tenant, tenants)).await;
    (tenant.key().clone(), result)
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

pub(crate) async fn tenant_migrations() -> laravel::Result<Arc<TenantMigrations>> {
    Ok(laravel::resolve::<TenantMigrations>().await?.into())
}

/// List tenants with their connection, server and database.
///
/// With `--json`, prints one JSON array on standard output and nothing else there: an object per
/// tenant with `key`, `connection`, `server`, `database`, `database_exists` and `error`. `server`
/// is the [registered server](crate::servers) the tenant's database is on, or `null` for the
/// default server. In single-database mode a tenant has no database of its own, so `server`,
/// `database` and `database_exists` are `null` (and the table leaves them out). Whether a
/// database exists is checked on the tenant's server; when that fails, `database_exists` is
/// `null`, `error` says why, the rest are still listed, and the command exits with `1`.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:list")]
pub struct ListTenants {
    #[command(flatten)]
    selection: Selection,
    /// Print a JSON array instead of a table, for scripts.
    #[arg(long)]
    json: bool,
}

/// One tenant in `tenants:list --json`.
#[derive(Debug, serde::Serialize)]
struct ListedTenant {
    key: String,
    connection: String,
    server: Option<String>,
    database: Option<String>,
    database_exists: Option<bool>,
    error: Option<String>,
}

#[command]
impl ListTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let per_tenant = with_config(|config| config.mode)? == Mode::Database;
        let mut targets = Targets::new(&tenants, &self.selection).await?;
        let mut listed = Vec::new();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let mut entry = ListedTenant {
                    key: tenant.key().to_string(),
                    connection: tenant.connection_name().to_owned(),
                    server: None,
                    database: None,
                    database_exists: None,
                    error: None,
                };
                if per_tenant {
                    // On the tenant's server.
                    let exists = Box::pin(crate::placement::scoped(tenant.placement(), async {
                        let database = database_name(tenant.key())?;
                        entry.database = Some(database.clone());
                        AnyDatabaseManager::from_config()?.exists(&database).await
                    }))
                    .await
                    .and_then(std::convert::identity);
                    match exists {
                        Ok(exists) => entry.database_exists = Some(exists),
                        Err(error) => entry.error = Some(error.to_string()),
                    }
                    entry.server = tenant.database_server().map(str::to_owned);
                }
                listed.push(entry);
            }
        }

        let failed = listed.iter().any(|tenant| tenant.error.is_some());
        if self.json {
            console.line(serde_json::to_string(&listed)?);
        } else if listed.is_empty() {
            console.info("No tenants.");
        } else if per_tenant {
            console.table(
                ["Tenant", "Connection", "Server", "Database", "Exists"],
                listed.into_iter().map(|tenant| {
                    let exists = match (tenant.database_exists, tenant.error) {
                        (_, Some(error)) => format!("unknown: {error}"),
                        (Some(true), None) => "yes".to_owned(),
                        _ => "no".to_owned(),
                    };
                    [
                        tenant.key,
                        tenant.connection,
                        tenant.server.unwrap_or_else(|| "default".to_owned()),
                        tenant.database.unwrap_or_default(),
                        exists,
                    ]
                }),
            );
        } else {
            console.table(
                ["Tenant", "Connection"],
                listed
                    .into_iter()
                    .map(|tenant| [tenant.key, tenant.connection]),
            );
        }
        Ok(u8::from(failed))
    }
}

/// Each tenant's database size and, for the disks named, its files.
///
/// With `--json`, prints one JSON array on standard output and nothing else there: an object per
/// tenant with `key`, `server`, `database`, `database_bytes`, `storage` (per disk named, `files`
/// and `bytes`) and `error`. A database is measured on the tenant's server: `server` is the
/// [registered server](crate::servers) it names, or `null` for the default server and in
/// single-database mode. A tenant that fails is reported and the rest go on; the command exits
/// with `1` if any failed.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:usage")]
pub struct TenantUsage {
    #[command(flatten)]
    selection: Selection,
    /// Also count the tenant's files on this disk. Repeat for more. Reads each file's size.
    #[arg(long = "disk", value_name = "NAME")]
    disks: Vec<String>,
    /// Print a JSON array instead of a table, for scripts.
    #[arg(long)]
    json: bool,
}

/// One tenant in `tenants:usage --json`.
#[derive(Debug, serde::Serialize)]
struct Usage {
    key: String,
    server: Option<String>,
    database: Option<String>,
    database_bytes: Option<u64>,
    storage: std::collections::BTreeMap<String, DiskUsage>,
    error: Option<String>,
}

/// A tenant's files on one disk.
#[derive(Debug, serde::Serialize)]
struct DiskUsage {
    files: u64,
    bytes: u64,
}

impl TenantUsage {
    async fn measure(
        &self,
        per_tenant: bool,
        tenant: &TenantEntry,
        usage: &mut Usage,
    ) -> laravel::Result<()> {
        let key = tenant.key();
        if per_tenant {
            // On the tenant's server, and only a database shown to be the tenant's.
            usage.database_bytes = Box::pin(crate::placement::scoped(tenant.placement(), async {
                let database = database_name(key)?;
                usage.database = Some(database.clone());
                let manager = AnyDatabaseManager::from_config()?;
                if !manager.exists(&database).await? {
                    return Ok(None);
                }
                Box::pin(crate::provisioning::check_owned(
                    key,
                    &database,
                    Some(tenant.database_identity()),
                    "tenants:usage",
                ))
                .await?;
                manager.size(&database).await
            }))
            .await??;
        }
        for disk in &self.disks {
            let (files, bytes) = crate::storage::usage(key, disk).await?;
            usage
                .storage
                .insert(disk.clone(), DiskUsage { files, bytes });
        }
        Ok(())
    }
}

#[command]
impl TenantUsage {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        // An unknown disk is refused before any tenant is read.
        for disk in &self.disks {
            laravel::storage::disk(disk)?;
        }
        let per_tenant = with_config(|config| config.mode)? == Mode::Database;
        let mut targets = Targets::new(&tenants, &self.selection).await?;
        let mut measured = Vec::new();
        let mut failed = 0_usize;
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let server = tenant.database_server().filter(|_| per_tenant);
                let mut usage = Usage {
                    key: tenant.key().to_string(),
                    server: server.map(str::to_owned),
                    database: None,
                    database_bytes: None,
                    storage: std::collections::BTreeMap::new(),
                    error: None,
                };
                if let Err(error) = self.measure(per_tenant, &tenant, &mut usage).await {
                    console.error(format!("{}: failed: {error}", tenant.key()));
                    usage.error = Some(error.to_string());
                    failed += 1;
                }
                measured.push(usage);
            }
        }

        if self.json {
            console.line(serde_json::to_string(&measured)?);
        } else if measured.is_empty() {
            console.info("No tenants.");
        } else {
            let files = |usage: &Usage| {
                if self.disks.is_empty() {
                    return "-".to_owned();
                }
                self.disks
                    .iter()
                    .map(|disk| match usage.storage.get(disk) {
                        Some(found) => format!(
                            "{disk}: {} files, {}",
                            found.files,
                            human_bytes(found.bytes)
                        ),
                        None => format!("{disk}: -"),
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            if per_tenant {
                let rows: Vec<[String; 4]> = measured
                    .iter()
                    .map(|usage| {
                        let database = match (&usage.error, usage.database_bytes) {
                            (Some(_), _) => "failed".to_owned(),
                            (None, Some(bytes)) => human_bytes(bytes),
                            (None, None) => "missing".to_owned(),
                        };
                        let server = usage.server.as_deref().unwrap_or("default").to_owned();
                        [usage.key.clone(), server, database, files(usage)]
                    })
                    .collect();
                console.table(["Tenant", "Server", "Database", "Files"], rows);
            } else {
                let rows: Vec<[String; 2]> = measured
                    .iter()
                    .map(|usage| [usage.key.clone(), files(usage)])
                    .collect();
                console.table(["Tenant", "Files"], rows);
            }
        }
        Ok(u8::from(failed > 0))
    }
}

/// `bytes` for people: `512 B`, `1.5 KiB`, `20.0 MiB`.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(clippy::cast_precision_loss, reason = "one decimal place is shown")]
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// Run pending tenant migrations, one tenant at a time, or `--concurrency` at once.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:migrate")]
pub struct MigrateTenants {
    #[command(flatten)]
    selection: Selection,
    /// How many tenants to migrate at once. Default 1.
    #[arg(long, value_name = "COUNT")]
    concurrency: Option<NonZeroUsize>,
    #[command(flatten)]
    rolling: crate::rolling::RollingOptions,
}

#[command]
impl MigrateTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        if self.rolling.any() {
            return Box::pin(self.rolling.handle(
                &self.selection,
                self.concurrency.is_some(),
                &tenants,
                console,
            ))
            .await;
        }
        require_database_mode("tenants:migrate")?;
        // Fail early, before touching any tenant, when there's nothing to run.
        tenant_migrations().await?;
        let mut targets = Targets::new(&tenants, &self.selection).await?;
        let mut summary = Summary::default();
        // The migrations run in this task, not on other threads, so each tenant's scope stays its
        // own, as in `Tenants::run_each_concurrent`. Each tenant's line is printed as it finishes.
        let limit = self.concurrency.map_or(1, NonZeroUsize::get);
        let mut pending = std::collections::VecDeque::new();
        let mut running = FuturesUnordered::new();
        let mut walk_error = None;
        let mut exhausted = false;
        loop {
            while running.len() < limit && walk_error.is_none() {
                if let Some(tenant) = pending.pop_front() {
                    running.push(migrate_one(tenant, &tenants));
                    continue;
                }
                if exhausted {
                    break;
                }
                match targets.next_chunk().await {
                    Ok(Some(chunk)) => pending.extend(chunk),
                    Ok(None) => exhausted = true,
                    Err(error) => walk_error = Some(error),
                }
            }
            let Some((key, result)) = running.next().await else {
                break;
            };
            summary.record(console, &key, result);
        }
        // Only once the tenants already started have finished.
        if let Some(error) = walk_error {
            return Err(error);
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
        if !self.selection.picks() && !self.all {
            console.error("Name a tenant with --tenant=KEY, or pass --all.");
            return Ok(1);
        }
        if self.selection.picks() && self.all {
            console.error("Pass --tenant=KEY or --all, not both.");
            return Ok(1);
        }
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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

/// Drop and recreate `tenant`'s database, then provision it, on the tenant's server.
async fn fresh(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<String> {
    Box::pin(crate::placement::scoped(
        tenant.placement(),
        Box::pin(fresh_here(tenant, tenants)),
    ))
    .await?
}

/// [`fresh`] inside the tenant's server.
async fn fresh_here(tenant: &TenantEntry, tenants: &Tenants) -> laravel::Result<String> {
    let config = with_config(Clone::clone)?;
    let database = database_name(tenant.key())?;
    // By name, then as the server sees it.
    crate::protected::refuse(&config, &database).await?;
    // A tenant that is down stays down in its new database (R5-4).
    let mut maintenance = None;
    if AnyDatabaseManager::from_config()?.exists(&database).await? {
        // Only the tenant's own database: an orphan isn't wiped in its name.
        maintenance = Box::pin(crate::provisioning::maintenance_before_drop(
            tenant,
            &database,
            "tenants:migrate-fresh",
        ))
        .await?;
        let dropped = crate::provisioning::drop_database(
            tenant.key(),
            tenant.placement(),
            tenant.connection_name(),
            "tenants:migrate-fresh",
            Some(tenants),
            false,
        )
        .await;
        if let Err(error) = dropped {
            // The state is in the database. If the server still drops it, nothing else has it.
            return Err(if maintenance.is_some() {
                error.context(format!(
                    "tenant `{key}` was down for maintenance, which its database records: once \
                     this has been run again, `tenants:down --tenant={key}` makes sure it stays \
                     down",
                    key = tenant.key()
                ))
            } else {
                error
            });
        }
    }
    // Loaded again: dropping cleared the row's identity, and the new database's identity is
    // stored by compare-and-set against what the row holds now.
    let tenant = tenants.find(tenant.key()).await?.ok_or_else(|| {
        laravel::Error::msg(format!(
            "tenant `{}`'s row was deleted while its database was dropped; nothing recreated",
            tenant.key()
        ))
    })?;
    let (report, _) = crate::provisioning::provision_keeping(
        &tenant,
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

/// Per-tenant database accounts (`tenant_database_users`):
/// create them for each selected tenant that has none (tenants provisioned before the setting
/// was on), or with `--rotate` give each a new password. After a rotation the previous password
/// keeps working, so connections other processes open meanwhile still log in, until
/// `--discard-old` stops it.
///
/// On MySQL that's a user per tenant, with `RETAIN CURRENT PASSWORD`. On PostgreSQL it's a group
/// role and two login roles per tenant: `--rotate` gives the idle login role a new password and
/// switches the tenant to it, and `--discard-old` gives the previous one a password nothing
/// stores and ends its sessions. Creating also grants the tenant's role what its database
/// already holds, makes any of its roles that are missing again, and is safe to run again. When
/// the server rejects a tenant's stored password (its role changed its own password), `--rotate`
/// refuses and `--rotate --repair` repairs it without the old one; either resets any settings
/// the tenant's roles gave themselves. Any other failure to check the password changes nothing.
/// Each tenant's changes run under its lock, a row in `tenant_database_user_locks`, and end by
/// logging in with what's stored.
///
/// Without `--rotate` or `--discard-old` on PostgreSQL it first revokes `PUBLIC`'s `CONNECT` on
/// the central database when the admin account owns it (`--dry-run` shows it); when another
/// role owns it, it prints the statement for that owner to run.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:db-users")]
pub struct TenantDatabaseUsers {
    #[command(flatten)]
    selection: Selection,
    #[command(flatten)]
    rotation: Rotation,
    /// Stop each account's previous password working.
    #[arg(long, conflicts_with = "rotate")]
    discard_old: bool,
    /// Say what would be done for each tenant, and change nothing.
    #[arg(long)]
    dry_run: bool,
}

/// `tenants:db-users`' `--rotate` and `--repair`.
#[derive(Debug, clap::Args)]
struct Rotation {
    /// Give each account a new password, keeping the previous one working. Refuses, changing
    /// nothing, when the server rejects the stored password (see `--repair`) or can't be asked.
    #[arg(long)]
    rotate: bool,
    /// With `--rotate`: when the server rejects the stored password (the tenant changed it, or
    /// the account was locked), discard it, end the old login role's sessions (PostgreSQL), and
    /// give the account a new one. Refuses when the stored password still logs in.
    #[arg(long, requires = "rotate")]
    repair: bool,
}

#[command]
impl TenantDatabaseUsers {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:db-users")?;
        let config = with_config(Clone::clone)?;
        let postgres = crate::postgres_roles::enabled(&config);
        // Registered servers have tenant accounts whatever `tenant_database_users` says.
        let servers = !crate::servers::names_if_set_up().await.is_empty();
        if !postgres && !crate::provisioning::uses_mysql_users(&config)? && !servers {
            console
                .error("`tenant_database_users` is off, or tenants aren't on MySQL or PostgreSQL.");
            return Ok(1);
        }
        let connections: Arc<crate::connections::TenantConnections> =
            laravel::resolve::<crate::connections::TenantConnections>()
                .await?
                .into();
        if postgres && !self.rotation.rotate && !self.discard_old {
            Box::pin(self.close_central(console)).await?;
        }
        let mut targets = Targets::new(&tenants, &self.selection).await?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let key = tenant.key();
                // On the tenant's server, whose admin account makes its accounts.
                let result = Box::pin(crate::placement::scoped(
                    tenant.placement(),
                    Box::pin(self.one(key, tenant.database_identity(), &config)),
                ))
                .await
                .and_then(std::convert::identity);
                if !self.dry_run {
                    // Register it afresh in this process, with the current password.
                    connections.forget(tenant.connection_name());
                    connections.forget(&crate::connections::admin_connection_name(
                        tenant.connection_name(),
                    ));
                }
                summary.record(console, key, result);
            }
        }
        Ok(summary.finish(
            console,
            if self.dry_run {
                "Would check"
            } else {
                "Checked"
            },
        ))
    }
}

impl TenantDatabaseUsers {
    /// One tenant, on the server in scope: its accounts, if that server has tenant accounts.
    async fn one(
        &self,
        key: &TenantKey,
        stored: &crate::StoredIdentity,
        config: &crate::TenancyConfig,
    ) -> laravel::Result<String> {
        let postgres = crate::postgres_roles::enabled(config);
        if !postgres && !crate::provisioning::uses_mysql_users(config)? {
            return Ok("skipped: its server has no tenant accounts".to_owned());
        }
        if !self.rotation.rotate && !self.discard_old {
            // Nothing is granted on a database that's another tenant's.
            let database = database_name(key)?;
            if AnyDatabaseManager::from_config()?.exists(&database).await? {
                Box::pin(crate::provisioning::require_own(key, &database, stored)).await?;
            }
        }
        if self.dry_run {
            self.planned(key, postgres).await
        } else if postgres {
            self.postgres(key).await
        } else {
            self.mysql(key).await
        }
    }

    /// The setup step on PostgreSQL: when `PUBLIC` may connect to the central database, revoke
    /// that if the admin account owns it, or else say what its owner should run.
    async fn close_central(&self, console: &mut Console) -> laravel::Result<()> {
        let Some(central) = crate::postgres_roles::central_connect().await? else {
            return Ok(());
        };
        if !central.owned() {
            console.warn(format!(
                "Tenant roles can connect to the central database {}: it is owned by `{}`, not \
                 the admin account `{}`, so as `{}` or a superuser run: {};",
                central.database,
                central.owner,
                central.admin,
                central.owner,
                central.statement()
            ));
        } else if self.dry_run {
            console.info(format!(
                "Would revoke CONNECT on the central database {} from PUBLIC: {};",
                central.database,
                central.statement()
            ));
        } else {
            crate::postgres_roles::revoke_central_connect(&central).await?;
            console.success(format!(
                "Revoked CONNECT on the central database {} from PUBLIC.",
                central.database
            ));
        }
        Ok(())
    }

    async fn mysql(&self, key: &TenantKey) -> laravel::Result<String> {
        if self.rotation.rotate {
            Box::pin(crate::tenant_users::rotate(key, self.rotation.repair)).await
        } else if self.discard_old {
            Box::pin(crate::tenant_users::discard_old(key))
                .await
                .map(|()| "discarded its previous password".to_owned())
        } else {
            let database = database_name(key)?;
            let made = Box::pin(crate::tenant_users::create(key, &database)).await?;
            Box::pin(crate::tenant_users::drop_retired(key)).await?;
            let message = if made {
                "created its user"
            } else {
                "has a user"
            };
            // An adopted tenant's views, routines, triggers and events have the admin account as
            // definer: made again as its own (R8-1).
            let owned = Box::pin(crate::tenant_users::own_definers(key, &database)).await?;
            Ok(if owned.is_empty() {
                message.to_owned()
            } else {
                format!(
                    "{message}; made again with its own account as definer: {}",
                    listed_objects(&owned)
                )
            })
        }
    }

    async fn postgres(&self, key: &TenantKey) -> laravel::Result<String> {
        if self.rotation.rotate {
            Box::pin(crate::postgres_roles::rotate(key, self.rotation.repair)).await
        } else if self.discard_old {
            Box::pin(crate::postgres_roles::discard_old(key)).await
        } else {
            let database = database_name(key)?;
            let made = Box::pin(crate::postgres_roles::create(key, &database)).await?;
            Box::pin(crate::postgres_roles::drop_retired(key)).await?;
            if made {
                return Ok("created its roles and granted them its database".to_owned());
            }
            // A role dropped by hand, or left out by a crash, is made again first.
            let restored = Box::pin(crate::postgres_roles::restore(key, &database)).await?;
            // Grants on what its database holds now, for a tenant that already had roles.
            Box::pin(crate::postgres_roles::grant(key, &database)).await?;
            Ok(if restored.is_empty() {
                "has roles; granted them what its database holds".to_owned()
            } else {
                format!(
                    "has roles; made {} again; granted them what its database holds",
                    restored
                        .iter()
                        .map(|role| format!("`{role}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
        }
    }

    async fn planned(&self, key: &TenantKey, postgres: bool) -> laravel::Result<String> {
        if postgres {
            return self.planned_postgres(key).await;
        }
        let has = crate::tenant_users::listed()
            .await?
            .iter()
            .any(|(stored, _)| stored == key.as_str());
        if !self.rotation.rotate && !self.discard_old {
            let database = database_name(key)?;
            let foreign = if AnyDatabaseManager::from_config()?.exists(&database).await? {
                Box::pin(crate::tenant_users::definers::foreign(key, &database)).await?
            } else {
                Vec::new()
            };
            let first = if has {
                "has a user"
            } else {
                "would create its user"
            };
            return Ok(if foreign.is_empty() {
                if has {
                    "has a user: nothing to do".to_owned()
                } else {
                    first.to_owned()
                }
            } else {
                format!(
                    "{first}; would make again with its own account as definer: {}",
                    listed_objects(&foreign)
                )
            });
        }
        Ok(match (has, self.rotation.rotate, self.discard_old) {
            (false, false, false) => "would create its user".to_owned(),
            (false, _, _) => "has no user: would fail".to_owned(),
            (true, true, _) if self.rotation.repair => {
                "would repair its password, if the server refuses the stored one: discard it \
                 and give the account only a new one, unlocked"
                    .to_owned()
            }
            (true, true, _) => "would rotate its password, keeping the stored one working \
                                until --discard-old"
                .to_owned(),
            (true, _, true) => "would discard its previous password".to_owned(),
            (true, false, false) => "has a user: nothing to do".to_owned(),
        })
    }

    /// Everything the real run would do for `key` on PostgreSQL, read without changing anything.
    async fn planned_postgres(&self, key: &TenantKey) -> laravel::Result<String> {
        let has = crate::postgres_roles::listed()
            .await?
            .iter()
            .any(|(stored, _)| stored == key.as_str());
        let database = database_name(key)?;
        let grants = crate::postgres_roles::planned_database_grants(&database);
        if !has {
            if self.rotation.rotate || self.discard_old {
                return Ok("has no roles: would fail".to_owned());
            }
            if let Some(problem) = crate::postgres_roles::grant_problem(key, &database).await {
                return Ok(format!("would fail: {problem}"));
            }
            return Ok(format!(
                "would create its roles (a group role and two login roles), log in as one, \
                 store its password, and {grants}"
            ));
        }
        if self.rotation.rotate {
            return crate::postgres_roles::planned_rotation(key, self.rotation.repair).await;
        }
        let missing = crate::postgres_roles::missing_roles(key).await?;
        let missing = missing
            .iter()
            .map(|role| format!("`{role}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if self.discard_old {
            return Ok(if missing.is_empty() {
                "would give its previous login role a password nothing stores, end its \
                 sessions, and give its large objects to the group"
                    .to_owned()
            } else {
                format!(
                    "would fail: its roles {missing} are missing (`tenants:db-users \
                     --tenant={key}` makes them again)"
                )
            });
        }
        if let Some(problem) = crate::postgres_roles::grant_problem(key, &database).await {
            return Ok(format!("would fail: {problem}"));
        }
        Ok(if missing.is_empty() {
            format!("has roles: would {grants}")
        } else {
            format!("has roles: would make {missing} again, then {grants}")
        })
    }
}

/// Objects whose definer isn't the tenant's account, as a list.
fn listed_objects(objects: &[crate::tenant_users::definers::Foreign]) -> String {
    objects
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
        let mut summary = Summary::default();
        while let Some(chunk) = targets.next_chunk().await? {
            for tenant in chunk {
                let statuses = Arc::new(Mutex::new(Vec::new()));
                let (recorded, migrations) = (Arc::clone(&statuses), Arc::clone(&migrations));
                let read = async move {
                    let status = migrations
                        .status(&laravel::db::default_connection()?)
                        .await?;
                    *recorded.lock().unwrap_or_else(PoisonError::into_inner) = status;
                    Ok(())
                };
                let roles = crate::config::with_config(crate::postgres_roles::enabled)?;
                let result = if roles {
                    // With per-tenant PostgreSQL roles the tenant's role can't read
                    // `tenant_migrations`, so it's read as the admin account, as the migrators
                    // do. Entered as a request first, so a tenant that isn't ready, or whose
                    // database carries another identity, is refused as it is without roles.
                    match tenant.run(async { Ok(()) }).await {
                        Ok(()) => Box::pin(crate::placement::scoped(
                            tenant.placement(),
                            tenant.run_provisioning(read),
                        ))
                        .await
                        .and_then(|ran| ran),
                        Err(error) => Err(error),
                    }
                } else {
                    tenant.run(read).await
                };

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
        let mut targets = Targets::new(&tenants, &self.selection).await?;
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
    /// With `--orphan`: what the key left is a schema in the central database
    /// ([`Isolation::Schema`](crate::Isolation::Schema)), not a database.
    #[arg(long, requires = "orphan")]
    schema: bool,
}

#[command]
impl DropTenantDatabase {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:drop-database")?;
        let key = TenantKey::parse(&self.tenant)?;
        let config = with_config(Clone::clone)?;
        let tenant = tenants.find(&key).await?;
        // An orphan is on the default server, under the default name.
        let place = tenant.as_ref().map_or_else(
            || {
                if self.schema {
                    crate::placement::Placement::standard_schema(&key)
                } else {
                    crate::placement::Placement::standard(&key)
                }
            },
            |tenant| tenant.placement().clone(),
        );
        let database = crate::placement::database_name(&config, &place)?;
        if !self.force {
            console.error(format!("Refusing to drop {database} without --force."));
            return Ok(1);
        }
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

        let connection = match (&tenant, self.orphan) {
            (Some(tenant), false) => tenant.connection_name().to_owned(),
            (None, true) => {
                let places = crate::placement::places(&tenants).await?;
                let names = if self.schema {
                    &places.schemas
                } else {
                    &places.databases
                };
                if let Some(owner) = names.get(&database) {
                    console.error(format!(
                        "{database} is the database that the tenant {owner} names, so it isn't an orphan."
                    ));
                    return Ok(1);
                }
                format!("tenant_{key}")
            }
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
        let report = crate::provisioning::deprovision(
            &key,
            &place,
            &connection,
            "tenants:drop-database",
            owner,
        )
        .await?;
        if report.dropped {
            console.success(format!("{key}: {report}"));
        } else {
            console.info(format!("{key}: {report}."));
        }
        Ok(0)
    }
}

/// Drop every tenant's database, or every one left after `--skip-tenant`, and keep the tenants'
/// rows. Run it before `migrate:fresh`, which drops only the central tables and would leave every
/// tenant's database behind with no tenant.
///
/// Each database is dropped as [`DropTenantDatabase`] drops one, with the same checks, and the
/// tenant's files go too on the disks in
/// [`delete_storage_on_deprovision`](crate::TenancyConfig::delete_storage_on_deprovision). One that
/// can't be dropped doesn't stop the others; the command then exits with status 1.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:drop-databases")]
pub struct DropTenantDatabases {
    #[command(flatten)]
    selection: Selection,
    /// Confirm dropping the databases. Nothing is dropped without it.
    #[arg(long)]
    force: bool,
}

#[command]
impl DropTenantDatabases {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:drop-databases")?;
        let targets = Targets::new(&tenants, &self.selection).await?;
        let (dropped, failed) = drop_each(&tenants, targets, self.force, console).await?;
        if !self.force {
            console.error("Refusing to drop tenants' databases without --force.");
            return Ok(1);
        }
        let message = format!("Dropped {dropped} databases, {failed} failed.");
        if failed > 0 {
            console.error(message);
            return Ok(1);
        }
        console.success(message);
        Ok(0)
    }
}

/// Drop the database of each of `targets`, or only list them without `force`, and count those
/// dropped and those that couldn't be.
pub(crate) async fn drop_each(
    tenants: &Tenants,
    mut targets: Targets<'_>,
    force: bool,
    console: &mut Console,
) -> laravel::Result<(usize, usize)> {
    let config = with_config(Clone::clone)?;
    crate::protected::central_known(&config)?;
    let (mut dropped, mut failed) = (0, 0);
    while let Some(chunk) = targets.next_chunk().await? {
        for entry in chunk {
            let key = entry.key().clone();
            if !force {
                console.line(format!("{key}: would be dropped"));
                continue;
            }
            match Box::pin(drop_one(&config, tenants, &entry)).await {
                Ok(report) => {
                    dropped += usize::from(report.dropped);
                    console.line(format!("{key}: {report}"));
                }
                Err(error) => {
                    failed += 1;
                    console.error(format!("{key}: {error}"));
                }
            }
        }
    }
    Ok((dropped, failed))
}

/// Drop `entry`'s database, unless it's the central or the template connection's.
async fn drop_one(
    config: &crate::TenancyConfig,
    tenants: &Tenants,
    entry: &TenantEntry,
) -> laravel::Result<crate::provisioning::DeprovisionReport> {
    let database = crate::placement::database_name(config, entry.placement())?;
    for on_server in [false, true] {
        if Box::pin(crate::protected::is_protected(config, &database, on_server)).await? {
            return Err(laravel::Error::msg(format!(
                "{database} is the central or template connection's database, so it wasn't dropped"
            )));
        }
    }
    crate::provisioning::deprovision(
        entry.key(),
        entry.placement(),
        entry.connection_name(),
        "tenants:drop-databases",
        Some(tenants),
    )
    .await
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
/// database: see the PostgreSQL database page, "Running without a role per tenant".
///
/// With per-tenant PostgreSQL roles (`tenant_database_users`) it also checks each tenant's
/// stored credential logs in, that its role can read its tables and owns nothing, and that no
/// tenant role carries settings it gave itself (`ALTER ROLE CURRENT_USER SET`); it lists roles
/// left behind and any membership the admin account still holds in a tenant role (left by a
/// crash; `--revoke-admin-memberships` removes them); and it warns, without failing, about every
/// database a tenant role can connect to besides its own, the central database included.
///
/// It exits with status 1 if any table isn't in `shared_tables`, any orphan is found, or any of
/// the tenant-role problems above (other than the warnings) is.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:doctor")]
pub struct Doctor {
    /// With per-tenant PostgreSQL roles: revoke every membership the admin account holds in a
    /// tenant role, which only a crash between granting and revoking one leaves.
    #[arg(long)]
    revoke_admin_memberships: bool,
}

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

        // Tenants that share the central database have their tables there.
        if with_config(|config| config.mode == Mode::SingleDatabase)? {
            tables.clear();
        }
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
        if with_config(|config| config.mode == Mode::SingleDatabase)? {
            console.info("Tenants share one database, so their tables belong in it.");
        } else if rows.is_empty() {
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

        failed |= Box::pin(report_row_level_security(console)).await?;
        if with_config(|config| config.mode == Mode::Database)? {
            // With per-tenant accounts, the central tables they need, as this release reads
            // them: until `migrate` has run, say so rather than fail on what follows.
            if let Err(error) = Box::pin(crate::tenant_lock::require_table(&with_config(
                Clone::clone,
            )?))
            .await
            {
                console.error(error.to_string());
                return Ok(1);
            }
            failed |= Box::pin(report_servers(console, None)).await?;
            failed |= Box::pin(report_orphans(console, self.revoke_admin_memberships)).await?;
            Box::pin(report_pending(console)).await?;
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
async fn report_orphans(console: &mut Console, revoke_memberships: bool) -> laravel::Result<bool> {
    let mut failed = Box::pin(report_orphans_here(console, revoke_memberships)).await?;
    for server in crate::servers::names_if_set_up().await {
        console.info(format!("On the server `{server}`:"));
        match Box::pin(crate::servers::scoped(
            Some(&server),
            Box::pin(report_orphans_here(console, revoke_memberships)),
        ))
        .await
        {
            Ok(result) => failed |= result?,
            Err(error) => {
                console.error(format!("The server `{server}` wasn't checked: {error}"));
                failed = true;
            }
        }
    }
    Ok(failed)
}

/// With row-level security: whether it holds, and which tables it leaves out. Returns whether
/// anything was wrong.
async fn report_row_level_security(console: &mut Console) -> laravel::Result<bool> {
    let config = with_config(Clone::clone)?;
    if !crate::rls::enabled(&config) {
        return Ok(false);
    }
    let rows = laravel::db::connection(&crate::rls::source(&config))?;
    if let Err(error) = crate::rls::check(&rows, &config).await {
        console.error(error.to_string());
        return Ok(true);
    }
    console.success("Row-level security holds for every declared tenant table.");
    let children = crate::rls::unprotected_children(&rows).await?;
    if !children.is_empty() {
        console.warn(format!(
            "These tables refer to a protected one and have no policies, so every tenant sees all their rows: {}. Protect them with `rls::protect_child`, unless they're central.",
            children.join(", ")
        ));
    }
    Ok(false)
}

/// Where `tenant`'s database is, when it isn't on the current server under the name that was found:
/// `named` is whether the tenant chose that name.
fn place_elsewhere(tenant: &TenantEntry, named: bool) -> Option<String> {
    if tenant.database_server() != crate::servers::current_name().as_deref() {
        return Some(match tenant.database_server() {
            Some(server) => format!("on the server `{server}`"),
            None => "on the default server".to_owned(),
        });
    }
    if tenant.placement().is_schema() {
        return Some("in a schema of the central database".to_owned());
    }
    (!named && tenant.placement().is_named()).then(|| "in the database it names".to_owned())
}

/// The tenant whose schema `schema` is, or the key it would belong to when it's nobody's: also one
/// left from before its tenant named another.
async fn schema_owner(
    tenants: &Tenants,
    places: &crate::placement::Places,
    schema: &str,
    prefix: usize,
) -> laravel::Result<Result<TenantEntry, String>> {
    let rest = schema.get(prefix..).unwrap_or_default();
    let named = places.schemas.get(schema);
    let Some(key) = named.cloned().or_else(|| TenantKey::parse(rest).ok()) else {
        return Ok(Err(rest.to_owned()));
    };
    let tenant = tenants.find(&key).await?.filter(|tenant| {
        let place = tenant.placement();
        place.is_schema() && (named.is_some() || !place.is_named())
    });
    Ok(tenant.ok_or_else(|| key.to_string()))
}

/// Report the accounts of the current server's tenants: what's wrong with them, and what's left of
/// them. Returns whether anything was.
async fn report_accounts(
    console: &mut Console,
    manager: &AnyDatabaseManager,
    accounts: AccountProblems,
    (postgres, revoke_memberships): (bool, bool),
) -> laravel::Result<bool> {
    let mut failed = report_credentials(console, accounts.credentials, postgres);
    failed |= report_privileges(console, accounts.privileges);
    failed |= report_definers(console, accounts.definers);
    failed |= Box::pin(report_leftover_mysql_users(console, manager)).await?;
    if postgres {
        failed |= Box::pin(report_leftover_roles(console, manager)).await?;
        failed |= Box::pin(report_admin_memberships(console, revoke_memberships)).await?;
        failed |= Box::pin(report_role_settings(console)).await?;
        Box::pin(report_connectable_databases(console)).await?;
    }
    Ok(failed)
}

/// The report's row for `database`, which would be the tenant's with `key`, unless it's that
/// tenant's: whether there's one is `known`, and `elsewhere` is where it has its database instead.
fn orphan_row(
    database: String,
    key: String,
    elsewhere: Option<String>,
    known: bool,
) -> Option<[String; 3]> {
    let advice = if key.starts_with(crate::backup::KEPT) {
        "a restore that didn't finish left it: it goes with the tenant's next restore, or with the tenant. Don't drop it while the tenant has no database: it may hold the tenant's data or maintenance state".to_owned()
    } else if let Some(place) = elsewhere {
        format!(
            "tenant `{key}` is {place}, so this database is never served; moving a tenant isn't supported: check its data, then drop it as the server's admin account"
        )
    } else if known {
        return None;
    } else {
        format!(
            "no tenant has this key; a new tenant created with it is refused this database if tenants store their database identity, and served it otherwise: check its data, then `tenants:drop-database --tenant={key} --orphan --force`"
        )
    };
    Some([database, key, advice])
}

/// [`report_orphans`] on the current server: the default one, or a registered server in scope.
/// A database there is a tenant's only when the tenant names this server.
async fn report_orphans_here(
    console: &mut Console,
    revoke_memberships: bool,
) -> laravel::Result<bool> {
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
    let mut accounts = AccountProblems::default();
    let postgres = with_config(crate::postgres_roles::enabled)?;
    let check_credentials = postgres || with_config(crate::provisioning::uses_mysql_users)??;
    let databases = manager.prefixed_databases().await?;
    let schemas = prefixed_schemas(&manager).await?;
    // Databases a tenant names itself, by what it names them.
    let places = if databases.is_empty() && schemas.is_empty() {
        crate::placement::Places::default()
    } else {
        crate::placement::places(&tenants).await?
    };
    let chosen = &places.databases;
    for schema in schemas {
        let found = Box::pin(schema_owner(&tenants, &places, &schema, prefix.len())).await?;
        let tenant = match found {
            Ok(tenant) => tenant,
            Err(key) => {
                let advice = format!(
                    "no tenant has this schema: check its data, then `tenants:drop-database --tenant={key} --orphan --schema --force`, or `DROP SCHEMA` it as the admin account when a tenant has the key"
                );
                orphans.push([format!("schema {schema}"), key, advice]);
                continue;
            }
        };
        if *tenant.database_identity() == crate::StoredIdentity::NotStored {
            unrecorded.push([schema.clone(), tenant.key().to_string()]);
        }
        if check_credentials {
            Box::pin(crate::placement::scoped(
                tenant.placement(),
                Box::pin(account_problems(
                    tenant.key(),
                    &schema,
                    postgres,
                    &mut accounts,
                )),
            ))
            .await?;
        }
    }
    for database in databases {
        let owner = chosen.get(&database).map(ToString::to_string);
        let rest = owner
            .as_deref()
            .unwrap_or_else(|| database.get(prefix.len()..).unwrap_or_default());
        // Where the tenant with this key has its database, when it isn't here.
        let mut elsewhere = None;
        let (key, known) = match TenantKey::parse(rest) {
            Ok(key) => {
                let found = tenants.find(&key).await?;
                elsewhere = found
                    .as_ref()
                    .and_then(|tenant| place_elsewhere(tenant, owner.is_some()));
                let tenant = found.filter(|_| elsewhere.is_none());
                if tenant.as_ref().is_some_and(|tenant| {
                    *tenant.database_identity() == crate::StoredIdentity::NotStored
                }) {
                    unrecorded.push([database.clone(), key.to_string()]);
                }
                if tenant.is_some() && check_credentials {
                    Box::pin(account_problems(&key, &database, postgres, &mut accounts)).await;
                }
                (key.to_string(), tenant.is_some())
            }
            // Not a key any tenant could have, so no tenant owns it.
            Err(_) => (rest.to_owned(), false),
        };
        orphans.extend(orphan_row(database, key, elsewhere, known));
    }

    let mut failed = report_unrecorded(console, unrecorded);
    failed |= Box::pin(report_accounts(
        console,
        &manager,
        accounts,
        (postgres, revoke_memberships),
    ))
    .await?;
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
/// whose account accepts an empty password. With per-tenant PostgreSQL roles (`postgres`): list
/// tenants without roles, or whose stored password can't be read or doesn't log in. Returns
/// whether any was found.
fn report_credentials(console: &mut Console, problems: Vec<[String; 2]>, postgres: bool) -> bool {
    if problems.is_empty() {
        return false;
    }
    let count = problems.len();
    let rows = problems.into_iter().map(|[key, problem]| {
        let advice = if problem.starts_with("no MySQL user") || problem.starts_with("no PostgreSQL role") {
            format!("`tenants:db-users --tenant={key}` creates one; until then its requests are refused")
        } else if problem.starts_with("its stored credentials can't be read") {
            "restore the application key they were encrypted with (`APP_PREVIOUS_KEYS`), then check again".to_owned()
        } else if problem.contains("are missing") {
            format!("`tenants:db-users --tenant={key}` makes them again")
        } else if problem.contains("couldn't be checked") {
            "nothing to repair yet: check the server can be reached, then run `tenants:doctor` again".to_owned()
        } else if postgres {
            format!(
                "`tenants:db-users --rotate --repair --tenant={key}`: the other login role gets a new password, and this one's is discarded and its sessions ended"
            )
        } else if problem.contains("empty password") {
            format!(
                "`tenants:db-users --rotate --tenant={key}`: with no working password to keep, the account gets only the new one"
            )
        } else {
            format!(
                "`tenants:db-users --rotate --repair --tenant={key}`: with no working password to keep, the account gets only the new one"
            )
        };
        [key, problem, advice]
    });
    if postgres {
        console.table(["Tenant", "PostgreSQL role", "Advice"], rows);
        console.error(format!(
            "{count} tenant(s) have no PostgreSQL role, or a stored password that doesn't log in."
        ));
    } else {
        console.table(["Tenant", "MySQL credential", "Advice"], rows);
        console.error(format!(
            "{count} tenant(s) have an empty or missing MySQL credential."
        ));
    }
    true
}

/// With per-tenant PostgreSQL roles: list tenants whose role can't read a table in their
/// database, or owns something there. Returns whether any was found.
fn report_privileges(console: &mut Console, problems: Vec<[String; 2]>) -> bool {
    if problems.is_empty() {
        return false;
    }
    let count = problems.len();
    let rows = problems.into_iter().map(|[key, problem]| {
        [
            key.clone(),
            problem,
            format!(
                "`tenants:db-users --tenant={key}` grants on what its database holds; an object the role owns was made by tenant code before the roles existed: reassign it to the admin account"
            ),
        ]
    });
    console.table(["Tenant", "Tenant role's privileges", "Advice"], rows);
    console.error(format!(
        "{count} tenant(s) have a role that can't use their tables, or owns objects."
    ));
    true
}

/// What `tenants:doctor` found wrong with tenants' own accounts, as `[key, problem]` rows.
#[derive(Default)]
struct AccountProblems {
    credentials: Vec<[String; 2]>,
    privileges: Vec<[String; 2]>,
    definers: Vec<[String; 2]>,
}

/// Check tenant `key`'s own account on the server in scope: its stored credential, and on
/// PostgreSQL its role's privileges, on MySQL the definers of its database's objects (R8-1).
async fn account_problems(
    key: &TenantKey,
    database: &str,
    postgres: bool,
    found: &mut AccountProblems,
) {
    let problem = if postgres {
        Box::pin(crate::postgres_roles::credential_problem(key, database)).await
    } else {
        Box::pin(crate::tenant_users::credential_problem(key, database)).await
    };
    let has_user = problem
        .as_deref()
        .is_none_or(|problem| !problem.starts_with("no MySQL user"));
    if let Some(problem) = problem {
        found.credentials.push([key.to_string(), problem]);
    }
    if postgres {
        if let Some(problem) =
            Box::pin(crate::postgres_roles::privilege_problem(key, database)).await
        {
            found.privileges.push([key.to_string(), problem]);
        }
    } else if has_user {
        match Box::pin(crate::tenant_users::definers::foreign(key, database)).await {
            Ok(foreign) if foreign.is_empty() => {}
            Ok(foreign) => found
                .definers
                .push([key.to_string(), listed_objects(&foreign)]),
            Err(error) => found
                .definers
                .push([key.to_string(), format!("couldn't be checked: {error}")]),
        }
    }
}

/// With per-tenant MySQL users: tenants whose views, routines, triggers or events have a definer
/// other than their own account (R8-1). Returns whether any was found.
fn report_definers(console: &mut Console, problems: Vec<[String; 2]>) -> bool {
    if problems.is_empty() {
        return false;
    }
    let count = problems.len();
    let rows = problems.into_iter().map(|[key, objects]| {
        [
            key.clone(),
            objects,
            format!(
                "`tenants:db-users --tenant={key}` makes them again with the tenant's own account as definer; until then the tenant's account can run its own code with the definer's rights"
            ),
        ]
    });
    console.table(["Tenant", "Objects with another definer", "Advice"], rows);
    console.error(format!(
        "{count} tenant(s) have views, routines, triggers or events whose definer isn't their own account, or a trigger that wasn't made again."
    ));
    true
}

/// With per-tenant PostgreSQL roles: list credentials rows whose database is gone, and roles
/// under the prefix that no row names: what a deprovisioning couldn't drop. Returns whether any
/// was found.
async fn report_leftover_roles(
    console: &mut Console,
    manager: &AnyDatabaseManager,
) -> laravel::Result<bool> {
    let mut left = Vec::new();
    let mut stored = Vec::new();
    for (key, login) in crate::postgres_roles::listed().await? {
        let gone = match TenantKey::parse(&key) {
            Ok(parsed) => !has_database(&parsed, manager).await?,
            Err(_) => true,
        };
        if gone {
            left.push([
                login.clone(),
                key.clone(),
                format!(
                    "its database is gone: drop the roles with `tenants:drop-database --tenant={key} --force` (add `--orphan` if no tenant has the key, and `--schema` too if it had a schema)"
                ),
            ]);
        }
        stored.push(login);
    }
    for (key, login) in crate::tenant_users::retired::all().await? {
        let advice = retired_advice(&key, manager).await?;
        left.push([login.clone(), key, advice]);
        stored.push(login);
    }
    for role in crate::postgres_roles::leftover_roles(&stored).await? {
        left.push([
            role,
            String::new(),
            "no stored credential names it: if no tenant uses it, `DROP OWNED BY` it in any database it has privileges in, then `DROP ROLE` it".to_owned(),
        ]);
    }
    if left.is_empty() {
        return Ok(false);
    }
    let count = left.len();
    console.table(["Leftover PostgreSQL role", "Tenant", "Advice"], left);
    console.error(format!(
        "{count} PostgreSQL role(s) outlived their tenant database."
    ));
    Ok(true)
}

/// With per-tenant PostgreSQL roles: list the admin account's memberships in tenant roles, and
/// with `revoke` revoke them. Returns whether any is left.
async fn report_admin_memberships(console: &mut Console, revoke: bool) -> laravel::Result<bool> {
    let held = crate::postgres_roles::admin_memberships().await?;
    if held.is_empty() {
        return Ok(false);
    }
    if revoke {
        crate::postgres_roles::revoke_admin_memberships(&held).await?;
        console.success(format!(
            "Revoked the admin account's membership in {} tenant role(s): {}.",
            held.len(),
            held.join(", ")
        ));
        return Ok(false);
    }
    let count = held.len();
    let rows = held.into_iter().map(|role| {
        [
            role,
            "left by a process that stopped between granting and revoking it: `tenants:doctor --revoke-admin-memberships` revokes it, as does the next `--discard-old` or `--rotate` on the tenant".to_owned(),
        ]
    });
    console.table(
        ["Tenant role the admin account is a member of", "Advice"],
        rows,
    );
    console.error(format!(
        "The admin account holds the privileges of {count} tenant role(s)."
    ));
    Ok(true)
}

/// With per-tenant PostgreSQL roles: list settings tenant roles gave themselves. Returns whether
/// any was found.
async fn report_role_settings(console: &mut Console) -> laravel::Result<bool> {
    let found = crate::postgres_roles::role_settings().await?;
    if found.is_empty() {
        return Ok(false);
    }
    let count = found.len();
    let rows = found.into_iter().map(|(role, scope, settings)| {
        [
            role,
            scope,
            settings,
            "set from inside the tenant (`ALTER ROLE CURRENT_USER SET`): `tenants:db-users --rotate --tenant=KEY` resets both its login roles".to_owned(),
        ]
    });
    console.table(["Tenant role", "In", "Its own settings", "Advice"], rows);
    console.error(format!("{count} tenant role setting(s) found."));
    Ok(true)
}

/// With per-tenant PostgreSQL roles: warn about every database a tenant login role can connect
/// to besides its own. A warning, not a failure: revoking `PUBLIC`'s `CONNECT` on `postgres` and
/// `template1` is recommended, not required.
async fn report_connectable_databases(console: &mut Console) -> laravel::Result<()> {
    let found = crate::postgres_roles::connectable_databases().await?;
    let central = crate::postgres_roles::central_connect().await?;
    if found.is_empty() {
        console.success("No tenant role can connect to a database other than its own.");
        return Ok(());
    }
    let rows = found.into_iter().map(|(database, who)| {
        let advice = if let Some(central) = central.as_ref().filter(|central| central.database == database && who == "PUBLIC") {
            if central.owned() {
                "the central database, which the admin account owns: `tenants:db-users` revokes PUBLIC's CONNECT on it".to_owned()
            } else {
                format!(
                    "the central database, owned by `{}`, not the admin account `{}`: as `{}` or a superuser, `{}`",
                    central.owner,
                    central.admin,
                    central.owner,
                    central.statement()
                )
            }
        } else if who == "PUBLIC" {
            format!(
                "every role, tenant roles included, may connect: as its owner or a superuser, `REVOKE CONNECT ON DATABASE \"{database}\" FROM PUBLIC` (see the PostgreSQL database page first: other applications and tools may rely on it)"
            )
        } else {
            format!("granted to a tenant role that isn't this database's: `REVOKE CONNECT ON DATABASE \"{database}\" FROM \"{who}\"`")
        };
        [database, who, advice]
    });
    console.table(
        ["Database a tenant role can connect to", "Through", "Advice"],
        rows,
    );
    console.warn(
        "Warning: tenant roles can connect to these databases. They can't create anything in them on PostgreSQL 15 or later, but they can read what PUBLIC may read. A dedicated server for tenants avoids the question.",
    );
    Ok(())
}

/// The schemas tenants may have: on PostgreSQL those in the central database under the prefix, when
/// the default server is the one in scope.
#[cfg_attr(
    not(feature = "postgres"),
    allow(clippy::unused_async, clippy::unused_async_trait_impl)
)]
async fn prefixed_schemas(manager: &AnyDatabaseManager) -> laravel::Result<Vec<String>> {
    #[cfg(feature = "postgres")]
    #[allow(irrefutable_let_patterns, reason = "a build with only some drivers")]
    if let AnyDatabaseManager::Postgres(postgres) = manager
        && crate::servers::current().is_none()
    {
        return postgres.clone().for_schemas().prefixed_databases().await;
    }
    let _ = manager;
    Ok(Vec::new())
}

/// Whether the database or schema of the tenant with `key` exists, where its row says it is; for a
/// key no tenant has, where the default would be.
async fn has_database(key: &TenantKey, manager: &AnyDatabaseManager) -> laravel::Result<bool> {
    let tenant = match laravel::container::resolve::<Tenants>().await {
        Ok(tenants) => tenants.find(key).await?,
        Err(_) => None,
    };
    let Some(tenant) = tenant.filter(|tenant| !tenant.placement().is_standard()) else {
        return manager.exists(&database_name(key)?).await;
    };
    Box::pin(crate::placement::scoped(tenant.placement(), async {
        AnyDatabaseManager::from_config()?
            .exists(&database_name(key)?)
            .await
    }))
    .await?
}

/// How to drop an account that a removal of tenant `key` left, which may have been made again since.
async fn retired_advice(key: &str, manager: &AnyDatabaseManager) -> laravel::Result<String> {
    let again = match TenantKey::parse(key) {
        Ok(parsed) => has_database(&parsed, manager).await?,
        Err(_) => false,
    };
    Ok(if again {
        format!(
            "a removal of the tenant left it, and the tenant has been made again with another: drop this one with `tenants:db-users --tenant={key}`"
        )
    } else {
        format!(
            "its database is gone: drop the account with `tenants:drop-database --tenant={key} --force` (add `--orphan` if no tenant has the key)"
        )
    })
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
    for (key, username) in crate::tenant_users::listed().await? {
        let gone = match TenantKey::parse(&key) {
            Ok(parsed) => !has_database(&parsed, manager).await?,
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
    for (key, username) in crate::tenant_users::retired::all().await? {
        let advice = retired_advice(&key, manager).await?;
        left.push([username, key, advice]);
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
    connection: &laravel::db::Connection,
    table: &str,
) -> laravel::Result<Option<String>> {
    use laravel::db::Driver;
    let sql = match connection.driver() {
        Driver::Postgres => {
            "SELECT string_agg(quote_ident(c.relname), ', ' ORDER BY c.relname) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE lower(c.relname) = lower($1::text) \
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

/// Make pending tenant databases ahead of time: see [`pending`](crate::pending).
///
/// With a count, makes that many; with `--fill`, as many as
/// [`pending_pool_size`](crate::TenancyConfig::pending_pool_size) lacks, the line
/// [`schedule_top_up`](crate::pending::schedule_top_up) schedules.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:pending-create")]
pub struct CreatePendingDatabases {
    /// How many to make.
    #[arg(
        value_name = "COUNT",
        conflicts_with = "fill",
        required_unless_present = "fill"
    )]
    count: Option<usize>,
    /// Make as many as the pool lacks.
    #[arg(long)]
    fill: bool,
}

#[command]
impl CreatePendingDatabases {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:pending-create")?;
        // The scheduled top-up runs whether or not the pool is on: off, it has nothing to do.
        if self.fill && with_config(|config| config.pending_pool_size == 0)? {
            console.info("The pending pool is off (`pending_pool_size` is 0): nothing to fill.");
            return Ok(0);
        }
        let made = crate::pending::create(if self.fill { None } else { self.count }).await?;
        if made.is_empty() {
            console.success("The pool is full: nothing to make.");
        } else {
            for name in &made {
                console.info(format!("Made pending database {name}"));
            }
            console.success(format!("Made {} pending database(s).", made.len()));
        }
        Ok(0)
    }
}

/// Drop pending tenant databases: every one not being claimed, and with `--stale` the claims
/// older than that which never finished, and with `--unrecorded` every database under the
/// pending prefix that no row records.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:pending-clear")]
pub struct ClearPendingDatabases {
    /// Also clear claims that started more than this many minutes ago and never finished.
    #[arg(long, value_name = "MINUTES")]
    stale: Option<u64>,
    /// Also drop databases under the pending prefix that no row records.
    #[arg(long)]
    unrecorded: bool,
}

#[command]
impl ClearPendingDatabases {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:pending-clear")?;
        let cleared = crate::pending::clear(
            self.stale
                .map(|minutes| std::time::Duration::from_secs(minutes.saturating_mul(60))),
            self.unrecorded,
        )
        .await?;
        for line in &cleared.done {
            console.info(line);
        }
        for line in &cleared.left {
            console.warn(line);
        }
        if cleared.done.is_empty() && cleared.left.is_empty() {
            console.success("Nothing to clear.");
        } else if cleared.left.is_empty() {
            console.success(format!(
                "Cleared {} pending database(s).",
                cleared.done.len()
            ));
        } else {
            console.error(format!(
                "Cleared {} pending database(s); {} left as they are (see above).",
                cleared.done.len(),
                cleared.left.len()
            ));
            return Ok(1);
        }
        Ok(0)
    }
}

/// List pending tenant databases by state.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:pending-list")]
pub struct ListPendingDatabases {}

#[command]
impl ListPendingDatabases {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:pending-list")?;
        let report = crate::pending::report().await?;
        print_pending(console, &report);
        Ok(0)
    }
}

/// The pool's rows as a table, then a line per state, then what's wrong: a row whose database is
/// missing, one built with migrations that aren't the start of today's, and a database under the
/// pending prefix that no row records. Pending databases are never orphans: no tenant key names
/// one.
fn print_pending(console: &mut Console, report: &crate::pending::Report) {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut rows = Vec::new();
    for (row, exists, current, problem) in &report.rows {
        match counts.iter_mut().find(|(state, _)| *state == row.state) {
            Some((_, count)) => *count += 1,
            None => counts.push((&row.state, 1)),
        }
        let note = match (exists, current) {
            _ if problem.is_some() => problem.clone().unwrap_or_default(),
            (false, _) if row.state == "claiming" => format!(
                "claimed by `{}`; its database was renamed or never made",
                row.claimed_by.as_deref().unwrap_or("?")
            ),
            (false, _) => "its database is missing: `tenants:pending-clear` removes the row".to_owned(),
            (true, false) => "stale: built with migrations that aren't the start of today's; a claim drops it, or `tenants:pending-clear`".to_owned(),
            (true, true) => match &row.claimed_by {
                Some(key) => format!("being claimed by `{key}`"),
                None => String::new(),
            },
        };
        rows.push([
            row.name.clone(),
            row.state.clone(),
            row.created_at.clone(),
            note,
        ]);
    }
    if rows.is_empty() {
        console.info("No pending database is recorded.");
    } else {
        console.table(["Pending database", "State", "Created", "Note"], rows);
        let summary: Vec<String> = counts
            .iter()
            .map(|(state, count)| format!("{count} {state}"))
            .collect();
        console.info(format!("Pending databases: {}.", summary.join(", ")));
    }
    let missing = report
        .rows
        .iter()
        .filter(|(row, exists, _, problem)| !exists && problem.is_none() && row.state != "claiming")
        .count();
    if missing > 0 {
        console.warn(format!(
            "{missing} pending row(s) have no database: `tenants:pending-clear` removes them."
        ));
    }
    let stale = report
        .rows
        .iter()
        .filter(|(_, exists, current, _)| *exists && !current)
        .count();
    if stale > 0 {
        console.warn(format!(
            "{stale} pending database(s) were built with migrations that aren't the start of today's: a claim drops them; `tenants:pending-clear` and `tenants:pending-create --fill` rebuild the pool."
        ));
    }
    if !report.unrecorded.is_empty() {
        console.warn(format!(
            "Database(s) under the pending prefix that no row records: {}. Check them, then `tenants:pending-clear --unrecorded`.",
            report.unrecorded.join(", ")
        ));
    }
}

/// `tenants:doctor`'s section on pending databases: with the pool on, the pool by state and
/// what's wrong with it; with it off, only databases or rows it left behind. Warnings only.
async fn report_pending(console: &mut Console) -> laravel::Result<()> {
    let on = with_config(|config| config.pending_pool_size > 0)?;
    match crate::pending::report().await {
        Ok(report) if on => print_pending(console, &report),
        Ok(report) if !report.rows.is_empty() || !report.unrecorded.is_empty() => {
            console.warn("The pending pool is off (`pending_pool_size` is 0), but it left these behind: `tenants:pending-clear --unrecorded` drops them.");
            print_pending(console, &report);
        }
        Err(error) if on => console.warn(format!("Pending databases weren't checked: {error}")),
        // Nothing left behind, or off and not set up here: nothing to report.
        _ => {}
    }
    Ok(())
}

// Database servers --------------------------------------------------------------------------------

/// Register a database server tenants may be placed on, by name. The admin account's password
/// comes from a prompt, or from the environment variable `--password-env` names; never from an
/// argument.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:server-add")]
pub struct AddDatabaseServer {
    /// The name tenants give in `Tenant::database_server`: lowercase letters, digits and `_`, at
    /// most 32 characters.
    name: String,
    /// The server's host name or address.
    #[arg(long)]
    host: String,
    /// The server's port.
    #[arg(long)]
    port: u16,
    /// The admin account: it creates and drops tenant databases and accounts there.
    #[arg(long)]
    username: String,
    /// The database the admin account connects to: `postgres` on PostgreSQL, and
    /// `information_schema` on MySQL, by default.
    #[arg(long, value_name = "DATABASE")]
    admin_database: Option<String>,
    /// Read the admin password from this environment variable instead of prompting.
    #[arg(long, value_name = "VAR")]
    password_env: Option<String>,
    /// Reach the server without TLS even off loopback: passwords and tenant data cross the
    /// network in clear text.
    #[arg(long)]
    insecure_plaintext: bool,
    /// Let tenants there connect as the admin account, with no account per tenant: every tenant
    /// on the server could reach every other's database. Needed for PostgreSQL before 16, or an
    /// admin account without `CREATEROLE`.
    #[arg(long)]
    insecure_shared_admin_account: bool,
    /// Accept an admin account that is a superuser (on MySQL: one with `SUPER`, `SYSTEM_USER`, a
    /// definer privilege, or a data privilege on `*.*`). It owns what tenant migrations create,
    /// so a routine, view or trigger a migration makes runs with rights over the whole server.
    #[arg(long)]
    insecure_superuser_admin_account: bool,
}

#[command]
impl AddDatabaseServer {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:server-add")?;
        // Refuse before asking for a password.
        crate::servers::check_settings(&with_config(Clone::clone)?)?;
        let password = match &self.password_env {
            Some(var) => match std::env::var(var) {
                Ok(password) if !password.is_empty() => password,
                _ => {
                    console.error(format!("The environment variable {var} is unset or empty."));
                    return Ok(1);
                }
            },
            None => console
                .password(format!("The password of `{}`", self.username))
                .required(true)
                .await
                // The prompt's error never carries the answer.
                .map_err(|error| laravel::Error::msg(format!("no password given: {error}")))?,
        };
        let added = Box::pin(crate::servers::add(crate::servers::NewServer {
            name: self.name.clone(),
            host: self.host,
            port: self.port,
            username: self.username,
            password,
            admin_database: self.admin_database,
            plaintext: self.insecure_plaintext,
            shared_account: self.insecure_shared_admin_account,
            superuser: self.insecure_superuser_admin_account,
        }))
        .await?;
        for warning in &added.warnings {
            console.warn(format!("Warning: {warning}."));
        }
        console.success(format!(
            "Registered the server `{}`, fingerprint {}.",
            self.name, added.fingerprint
        ));
        Ok(0)
    }
}

/// List the registered database servers.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:server-list")]
pub struct ListDatabaseServers {}

#[command]
impl ListDatabaseServers {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:server-list")?;
        let servers = crate::servers::all().await?;
        if servers.is_empty() {
            console.info("No database servers are registered.");
            return Ok(0);
        }
        let rows = servers.iter().map(|server| {
            [
                server.name.clone(),
                format!("{}:{}", server.host, server.port),
                server.username.clone(),
                if server.requires_tls() {
                    "required"
                } else {
                    "not required"
                }
                .to_owned(),
                if server.tenant_accounts() {
                    "per tenant"
                } else {
                    "shared admin account"
                }
                .to_owned(),
                server.fingerprints.join(", "),
            ]
        });
        console.table(
            [
                "Server",
                "Address",
                "Admin",
                "TLS",
                "Tenant accounts",
                "Accepted fingerprints",
            ],
            rows,
        );
        Ok(0)
    }
}

/// Reach each registered database server as its admin account, and check its fingerprint.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:server-check")]
pub struct CheckDatabaseServers {
    /// Only this server.
    name: Option<String>,
}

#[command]
impl CheckDatabaseServers {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:server-check")?;
        let failed = Box::pin(report_servers(console, self.name.as_deref())).await?;
        Ok(u8::from(failed))
    }
}

/// Check every registered server (or only `only`): reachable, an accepted fingerprint, and a
/// warning for each whose tenants share the admin account, whose admin account is a superuser,
/// or that is reached without TLS off loopback. Returns whether any failed.
async fn report_servers(console: &mut Console, only: Option<&str>) -> laravel::Result<bool> {
    // Doctor, before servers are set up: nothing to say.
    if only.is_none() && crate::servers::names_if_set_up().await.is_empty() {
        return Ok(false);
    }
    let servers = crate::servers::all().await?;
    let mut failed = false;
    let mut found = false;
    for server in servers
        .iter()
        .filter(|server| only.is_none_or(|name| server.name == name))
    {
        found = true;
        match crate::servers::check(server).await {
            Ok(checked) => {
                console.success(format!(
                    "The server `{}` answers with an accepted fingerprint ({}).",
                    server.name, checked.fingerprint
                ));
                if let Some(rights) = &checked.superuser {
                    console.warn(format!(
                        "Warning: {}.",
                        crate::servers::superuser_warning(server, rights)
                    ));
                }
            }
            Err(problem) => {
                failed = true;
                console.error(format!("The server `{}`: {problem}", server.name));
            }
        }
        if !server.tenant_accounts() {
            console.warn(format!(
                "Warning: the server `{}` has no account per tenant: its tenants connect as the \
                 admin account, which can manage the server and reach every tenant's database \
                 there.",
                server.name
            ));
        }
        if !server.requires_tls() && !crate::servers::is_loopback(&server.host) {
            console.warn(format!(
                "Warning: the server `{}` is reached without TLS: passwords and tenant data cross \
                 the network in clear text.",
                server.name
            ));
        }
    }
    if let Some(name) = only.filter(|_| !found) {
        console.error(format!("No server named `{name}` is registered."));
        return Ok(true);
    }
    Ok(failed)
}

/// Accept the fingerprint a registered server reports now, beside those already accepted: after
/// a failover to a replica, or a PostgreSQL major upgrade that made a new cluster.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:server-trust")]
pub struct TrustDatabaseServer {
    /// The server.
    name: String,
}

#[command]
impl TrustDatabaseServer {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:server-trust")?;
        let (fingerprint, new) = Box::pin(crate::servers::trust(&self.name)).await?;
        if new {
            console.success(format!(
                "The server `{}` is trusted with the fingerprint {fingerprint}.",
                self.name
            ));
        } else {
            console.info(format!(
                "The server `{}`'s fingerprint {fingerprint} was already accepted.",
                self.name
            ));
        }
        Ok(0)
    }
}

/// Remove a registered database server. Refused while any tenant names it, or any tenant
/// account recorded on it remains.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:server-remove")]
pub struct RemoveDatabaseServer {
    /// The server.
    name: String,
}

#[command]
impl RemoveDatabaseServer {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        require_database_mode("tenants:server-remove")?;
        if crate::servers::read(&self.name).await?.is_none() {
            console.error(format!("No server named `{}` is registered.", self.name));
            return Ok(1);
        }
        let mut using = Vec::new();
        let mut walk = tenants.walk(NonZeroUsize::new(500).unwrap_or(NonZeroUsize::MIN));
        while let Some(chunk) = walk.next_chunk().await? {
            using.extend(
                chunk
                    .iter()
                    .filter(|tenant| tenant.database_server() == Some(self.name.as_str()))
                    .map(|tenant| tenant.key().to_string()),
            );
        }
        if !using.is_empty() {
            let shown = using
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            console.error(format!(
                "Refusing to remove the server `{}`: {} tenant(s) name it ({shown}). Deprovision \
                 them first; moving a tenant between servers isn't supported.",
                self.name,
                using.len()
            ));
            return Ok(1);
        }
        let accounts = crate::servers::accounts_on(&self.name).await?;
        if accounts > 0 {
            console.error(format!(
                "Refusing to remove the server `{}`: {accounts} tenant account(s) are recorded on \
                 it. Deprovision their tenants, or drop them with `tenants:drop-database`.",
                self.name
            ));
            return Ok(1);
        }
        crate::servers::remove(&self.name).await?;
        console.success(format!("Removed the server `{}`.", self.name));
        Ok(0)
    }
}
