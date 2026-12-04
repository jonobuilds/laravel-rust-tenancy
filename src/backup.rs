//! Back up and restore tenant databases: `tenants:backup` and `tenants:restore`.
//!
//! **`tenants:restore` is experimental.** It drops and recreates the tenant's database, and has not had an independent review. `tenants:backup` is not.
//!
//! In database-per-tenant mode only. Each backup is one file, `{key}.pgdump` (PostgreSQL, from
//! `pg_dump --format=custom`), `{key}.sql` (MySQL, from `mysqldump`) or `{key}.sqlite` (SQLite,
//! from `VACUUM INTO`), and a manifest beside it, `{file}.manifest`: the tenant's key, the driver,
//! the file's size and SHA-256, encrypted with the application's key. `tenants:restore` restores
//! only a file whose manifest decrypts with that key and matches it, for the tenant it names, so
//! it refuses a file another application made, a file that was altered, and one tenant's backup
//! given for another, before anything is dropped.
//!
//! A restore keeps the tenant's maintenance state from before it, not the backup's. Take the
//! tenant down first (`tenants:down`), check the restored data, then bring it up.
//!
//! With an account per tenant (`tenant_database_users`, or a tenant on a registered server), a
//! restore takes the tenant's lock before dropping anything and grants the restored database to
//! the tenant's own account under it: on PostgreSQL with a grant run's checks on what the backup
//! brought in (`EXECUTE` default-deny, and a refusal for an unpinned `SECURITY DEFINER` routine
//! or an object another role owns, leaving the database closed to the tenant).
//!
//! **A backup holds the tenant's data.** The files are created readable by their owner only
//! (`0600`); keep them as you keep the database. Anyone with the application's key can make a
//! manifest, so the key is what a restore trusts.
//!
//! The PostgreSQL and MySQL client tools must be installed: see [`BackupTools`]. They log in as
//! the template connection's account, from its URL. **No password is passed as an argument**:
//! PostgreSQL's goes in `PGPASSWORD`, MySQL's in an option file only the current user can read,
//! deleted when the tool exits.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use laravel::config::database::Source;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel::db::Driver;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::config::with_config;
use crate::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use crate::{TenancyConfig, TenantEntry, TenantKey, Tenants};

/// The manifest format this version writes and reads.
const FORMAT: u32 = 1;

/// Where `tenants:backup` and `tenants:restore` find the database client tools.
///
/// By default, `pg_dump`, `pg_restore`, `mysqldump` and `mysql` on the `PATH`. Set it as a
/// configuration section to use others:
///
/// ```no_run
/// use laravel_rust_tenancy::backup::BackupTools;
///
/// laravel::Application::configure().with_config(|config, _env| {
///     config.set(BackupTools {
///         pg_dump: "/opt/postgresql/18/bin/pg_dump".into(),
///         pg_restore: "/opt/postgresql/18/bin/pg_restore".into(),
///         ..BackupTools::default()
///     });
/// });
/// ```
#[derive(Debug, Clone)]
pub struct BackupTools {
    /// PostgreSQL's `pg_dump`.
    pub pg_dump: PathBuf,
    /// PostgreSQL's `pg_restore`.
    pub pg_restore: PathBuf,
    /// MySQL's `mysqldump` (`mariadb-dump` for MariaDB).
    pub mysqldump: PathBuf,
    /// MySQL's `mysql` client (`mariadb` for MariaDB).
    pub mysql: PathBuf,
}

impl Default for BackupTools {
    fn default() -> Self {
        Self {
            pg_dump: "pg_dump".into(),
            pg_restore: "pg_restore".into(),
            mysqldump: "mysqldump".into(),
            mysql: "mysql".into(),
        }
    }
}

fn tools() -> BackupTools {
    laravel::config()
        .get::<BackupTools>()
        .cloned()
        .unwrap_or_default()
}

/// What a backup's manifest records, encrypted with the application's key.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Manifest {
    format: u32,
    tenant: String,
    driver: String,
    bytes: u64,
    sha256: String,
}

fn driver_name(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => "postgres",
        Driver::MySql => "mysql",
        Driver::MariaDb => "mariadb",
        Driver::Sqlite => "sqlite",
    }
}

fn extension(driver: Driver) -> &'static str {
    match driver {
        Driver::Postgres => "pgdump",
        Driver::MySql | Driver::MariaDb => "sql",
        Driver::Sqlite => "sqlite",
    }
}

fn manifest_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".manifest");
    PathBuf::from(name)
}

fn failure(message: impl Into<String>) -> laravel::Error {
    laravel::Error::msg(message.into())
}

/// Back up tenant databases, each to `DIR/{key}.{ext}` with a manifest beside it.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:backup")]
pub struct BackupTenants {
    /// The directory to write to. Created, readable by its owner only, if it doesn't exist.
    #[arg(long, value_name = "DIR")]
    to: PathBuf,
    /// Only this tenant, by key. Repeat it for several. Every tenant without it.
    #[arg(long = "tenant", value_name = "KEY")]
    tenants: Vec<String>,
    /// How many tenants to read at a time, when backing up every tenant.
    #[arg(long, value_name = "COUNT", default_value = "100")]
    chunk: std::num::NonZeroUsize,
}

#[command]
impl BackupTenants {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        crate::provisioning::require_database_mode("tenants:backup")?;
        prepare_directory(&self.to)?;
        let mut succeeded = 0;
        let mut failed = Vec::new();
        let mut record = |console: &mut Console,
                          key: &TenantKey,
                          result: laravel::Result<String>| {
            match result {
                Ok(message) => {
                    succeeded += 1;
                    console.line(format!("{key}: {message}"));
                }
                Err(error) => {
                    console.error(format!("{key}: failed: {error}"));
                    failed.push(key.to_string());
                }
            }
        };
        if self.tenants.is_empty() {
            let mut walk = tenants.walk(self.chunk);
            while let Some(chunk) = walk.next_chunk().await? {
                for entry in chunk {
                    let result = Box::pin(backup(&entry, &self.to)).await;
                    record(console, entry.key(), result);
                }
            }
        } else {
            let keys = self
                .tenants
                .iter()
                .map(TenantKey::parse)
                .collect::<laravel::Result<Vec<_>>>()?;
            for key in keys {
                let result = match tenants.find(&key).await? {
                    Some(entry) => Box::pin(backup(&entry, &self.to)).await,
                    None => Err(failure("no such tenant")),
                };
                record(console, &key, result);
            }
        }
        let message = format!("Backed up {succeeded} tenants, {} failed.", failed.len());
        if failed.is_empty() {
            console.success(message);
            Ok(0)
        } else {
            console.error(message);
            Ok(1)
        }
    }
}

/// Experimental: restore one tenant's database from a backup `tenants:backup` made.
/// It drops and recreates the tenant's database, and has not had an independent review.
#[derive(Debug, clap::Parser)]
#[command(name = "tenants:restore")]
pub struct RestoreTenant {
    /// The tenant to restore, by key.
    #[arg(long, value_name = "KEY")]
    tenant: String,
    /// The backup file; its manifest must be beside it, as `FILE.manifest`.
    #[arg(long, value_name = "FILE")]
    from: PathBuf,
    /// Confirm dropping the tenant's database and replacing it with the backup.
    #[arg(long)]
    force: bool,
    /// Run outside the `local` and `testing` environments.
    #[arg(long)]
    production: bool,
}

#[command]
impl RestoreTenant {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        crate::provisioning::require_database_mode("tenants:restore")?;
        if !self.force {
            console.error("Refusing to replace a tenant's database without --force.");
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
        let config = with_config(Clone::clone)?;
        let key = TenantKey::parse(&self.tenant)?;
        let Some(entry) = tenants.find(&key).await? else {
            console.error(format!("{key}: no such tenant"));
            return Ok(1);
        };

        // On the tenant's server: its database, the server's admin account, and the tenant's
        // own account there.
        let restored = Box::pin(crate::servers::scoped(entry.database_server(), async {
            Box::pin(restore(&entry, &self.from, &config)).await
        }))
        .await
        .and_then(std::convert::identity);
        match restored {
            Ok(message) => {
                console.success(format!("{key}: {message}"));
                Ok(0)
            }
            Err(error) => {
                console.error(format!("{key}: failed: {error}"));
                Ok(1)
            }
        }
    }
}

/// Create `directory` readable by its owner only, if it doesn't exist.
fn prepare_directory(directory: &Path) -> laravel::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory).map_err(|error| {
        failure(format!(
            "couldn't create `{}`: {error}",
            directory.display()
        ))
    })
}

/// A file only its owner can read and write, created new.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(unix)]
fn make_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Removes a path when dropped, unless kept.
struct Cleanup(Option<PathBuf>);

impl Cleanup {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn sha256(path: &Path) -> laravel::Result<(u64, String)> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)
        .map_err(|error| failure(format!("couldn't read `{}`: {error}", path.display())))?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    let mut bytes = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| failure(format!("couldn't read `{}`: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let hex = digest.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    Ok((bytes, hex))
}

/// Back up `entry`'s database, on the server it names, into `directory`.
async fn backup(entry: &TenantEntry, directory: &Path) -> laravel::Result<String> {
    Box::pin(crate::servers::scoped(
        entry.database_server(),
        Box::pin(backup_here(entry, directory)),
    ))
    .await?
}

/// [`backup`] on the tenant's server.
async fn backup_here(entry: &TenantEntry, directory: &Path) -> laravel::Result<String> {
    let key = entry.key();
    let config = with_config(Clone::clone)?;
    let database = crate::driver::database_name(&config, key)?;
    let manager = AnyDatabaseManager::from_config()?;
    if !manager.exists(&database).await? {
        return Err(failure("the tenant has no database"));
    }
    // Only a database shown to be the tenant's is read.
    Box::pin(crate::provisioning::check_owned(
        key,
        &database,
        Some(entry.database_identity()),
        "tenants:backup",
    ))
    .await?;
    let driver = manager.driver();
    let file = directory.join(format!("{key}.{}", extension(driver)));
    let manifest = manifest_path(&file);
    if file.exists() || manifest.exists() {
        return Err(failure(format!(
            "`{}` already exists; backups are never overwritten",
            file.display()
        )));
    }
    let partial = directory.join(format!(
        ".{key}.{}.partial-{}",
        extension(driver),
        std::process::id()
    ));
    let cleanup = Cleanup(Some(partial.clone()));

    match &manager {
        #[cfg(feature = "sqlite")]
        AnyDatabaseManager::Sqlite(sqlite) => {
            sqlite_backup(&sqlite.path(&database)?, &partial).await?;
        }
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                unreachable_patterns,
                reason = "a server driver's arm, in a SQLite-only build"
            )
        )]
        _ => {
            let login = Login::from_template(&config, driver)?;
            if driver == Driver::Postgres {
                login
                    .pg_dump(&tools().pg_dump, &database, &partial)
                    .run(None)
                    .await?;
            } else {
                // The marker table last, so a restore loads it after everything else: until then
                // the database has no marker, and requests for the tenant are refused instead of
                // seeing it half loaded.
                login
                    .mysqldump(&tools().mysqldump, &database, &partial, Some(MARKER))?
                    .run(None)
                    .await?;
                let marker =
                    directory.join(format!(".{key}.marker.partial-{}", std::process::id()));
                let marker_cleanup = Cleanup(Some(marker.clone()));
                login
                    .mysqldump(&tools().mysqldump, &database, &marker, None)?
                    .only(MARKER)
                    .run(None)
                    .await?;
                append(&marker, &partial)?;
                drop(marker_cleanup);
            }
        }
    }
    make_private(&partial)
        .map_err(|error| failure(format!("couldn't protect the backup: {error}")))?;

    let (bytes, sha256) = sha256(&partial)?;
    let sealed = laravel::crypt::encrypt(Manifest {
        format: FORMAT,
        tenant: key.to_string(),
        driver: driver_name(driver).to_owned(),
        bytes,
        sha256,
    })
    .map_err(|error| failure(format!("couldn't seal the manifest: {error}")))?;

    let manifest_partial = PathBuf::from(format!("{}.partial", manifest.display()));
    let manifest_cleanup = Cleanup(Some(manifest_partial.clone()));
    {
        use std::io::Write as _;
        let mut out = create_private(&manifest_partial)
            .map_err(|error| failure(format!("couldn't write the manifest: {error}")))?;
        out.write_all(sealed.as_bytes())
            .and_then(|()| out.sync_all())
            .map_err(|error| failure(format!("couldn't write the manifest: {error}")))?;
    }
    std::fs::rename(&partial, &file)
        .map_err(|error| failure(format!("couldn't move the backup into place: {error}")))?;
    cleanup.keep();
    std::fs::rename(&manifest_partial, &manifest)
        .map_err(|error| failure(format!("couldn't move the manifest into place: {error}")))?;
    manifest_cleanup.keep();
    Ok(format!("backed up to {} ({bytes} bytes)", file.display()))
}

/// The marker table, loaded last on MySQL.
const MARKER: &str = crate::provisioning::TABLE;

/// Append `from`'s bytes to `to`.
fn append(from: &Path, to: &Path) -> laravel::Result<()> {
    let mut input = std::fs::File::open(from)
        .map_err(|error| failure(format!("couldn't read `{}`: {error}", from.display())))?;
    let mut output = std::fs::OpenOptions::new()
        .append(true)
        .open(to)
        .map_err(|error| failure(format!("couldn't write `{}`: {error}", to.display())))?;
    std::io::copy(&mut input, &mut output)
        .and_then(|_| output.sync_all())
        .map_err(|error| failure(format!("couldn't write `{}`: {error}", to.display())))?;
    Ok(())
}

/// Read and check `file`'s manifest for `key` on `driver`, and the file against it.
fn verified(file: &Path, key: &TenantKey, driver: Driver) -> laravel::Result<()> {
    let manifest = manifest_path(file);
    let sealed = std::fs::read_to_string(&manifest).map_err(|error| {
        failure(format!(
            "couldn't read the manifest `{}`: {error}",
            manifest.display()
        ))
    })?;
    let manifest: Manifest = laravel::crypt::decrypt(sealed.trim()).map_err(|_| {
        failure("the manifest wasn't made by this application with its current key, or was altered")
    })?;
    if manifest.format != FORMAT {
        return Err(failure(format!(
            "the manifest's format {} isn't one this version reads",
            manifest.format
        )));
    }
    if manifest.tenant != key.as_str() {
        return Err(failure(format!(
            "the backup is tenant `{}`'s, not `{key}`'s",
            manifest.tenant
        )));
    }
    if manifest.driver != driver_name(driver) {
        return Err(failure(format!(
            "the backup is from {}, but tenants here use {}",
            manifest.driver,
            driver_name(driver)
        )));
    }
    let (bytes, sha256) = sha256(file)?;
    if bytes != manifest.bytes || sha256 != manifest.sha256 {
        return Err(failure(
            "the backup file doesn't match its manifest: it was altered or truncated",
        ));
    }
    Ok(())
}

/// Replace `entry`'s database with `file`, then check the tenant can be entered.
async fn restore(
    entry: &TenantEntry,
    file: &Path,
    config: &TenancyConfig,
) -> laravel::Result<String> {
    let key = entry.key();
    let database = crate::driver::database_name(config, key)?;
    let manager = AnyDatabaseManager::from_config()?;
    let driver = manager.driver();

    // Everything is checked before anything is dropped.
    verified(file, key, driver)?;
    let login = match driver {
        Driver::Sqlite => None,
        _ => Some(Login::from_template(config, driver)?),
    };

    // A database the configuration protects, such as the central one, is never replaced.
    Box::pin(crate::protected::refuse(config, &database)).await?;
    // Nor one that isn't shown to be the tenant's.
    if manager.exists(&database).await? {
        Box::pin(crate::provisioning::check_owned(
            key,
            &database,
            Some(entry.database_identity()),
            "tenants:restore",
        ))
        .await?;
    }

    // Close this process's pools for the tenant, before the drop and again after the load, so
    // no request keeps a connection to the database that was replaced.
    let connections: std::sync::Arc<crate::connections::TenantConnections> =
        laravel::resolve::<crate::connections::TenantConnections>()
            .await?
            .into();
    let forget = || {
        connections.forget(entry.connection_name());
        connections.forget(&crate::connections::admin_connection_name(
            entry.connection_name(),
        ));
    };
    // The tenant's own account, when it has one: its lock is taken now and held until the
    // restored database is granted to it, so no account change for the tenant runs meanwhile.
    let exists = manager.exists(&database).await?;
    let held = Box::pin(Held::take(config, key)).await?;
    let roles = held.roles();
    forget();
    // The tenant keeps the maintenance state it has now, not the backup's. If it can't be read
    // (a database that isn't the tenant's own, say), the backup's state stands.
    let mut before = None;
    let loaded = async {
        if exists {
            before = crate::maintenance::status(entry).await.ok();
            manager.drop(&database).await?;
        }
        Box::pin(load(&manager, &database, file, login.as_ref(), roles)).await
    }
    .await;
    forget();
    let granted = Box::pin(held.release(key, &database, loaded.is_ok())).await;
    if let Err(error) = loaded {
        return Err(failure(format!(
            "{error}. The tenant's database is now empty or partly restored, and requests for it \
             are refused until a restore succeeds{}",
            granted.err().map_or_else(String::new, |undone| format!(
                "; and its account's preparation couldn't be undone ({undone})"
            ))
        )));
    }
    granted.map_err(|error| {
        failure(format!(
            "restored, but the database couldn't be granted to the tenant's own account \
             ({error}). It's closed to the tenant, and its requests are refused, until \
             `tenants:db-users --tenant={key}` succeeds"
        ))
    })?;

    // Put back the maintenance state first, so a tenant that was down is up for as short a time
    // as possible: from loading the backup's marker to here.
    let restored = crate::maintenance::status(entry).await.map_err(|error| {
        failure(format!(
            "restored, but the tenant refuses the database: {error}"
        ))
    })?;
    let state = match (before, restored) {
        (Some(Some(maintenance)), _) => {
            crate::maintenance::down(entry, maintenance).await?;
            "; still down for maintenance"
        }
        (Some(None), Some(_)) => {
            crate::maintenance::up(entry).await?;
            "; still up"
        }
        (None, Some(_)) => "; down for maintenance, as the backup was",
        _ => "",
    };
    // The restored database is served only if its marker carries the tenant's stored identity.
    entry.run(async { Ok(()) }).await.map_err(|error| {
        failure(format!(
            "restored, but the tenant refuses the database: {error}"
        ))
    })?;
    Ok(format!("restored from {}{state}", file.display()))
}

/// Load `file` into the tenant's `database`, which was dropped: SQLite's file copied into place,
/// or a new database (closed to every role, with PostgreSQL `roles`) loaded by the client tools.
async fn load(
    manager: &AnyDatabaseManager,
    database: &str,
    file: &Path,
    login: Option<&Login>,
    roles: bool,
) -> laravel::Result<()> {
    let driver = manager.driver();
    match manager {
        #[cfg(feature = "sqlite")]
        AnyDatabaseManager::Sqlite(sqlite) => {
            let target = sqlite.path(database)?;
            sqlite_restore(file, &target).await
        }
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                unreachable_patterns,
                reason = "a server driver's arm, in a SQLite-only build"
            )
        )]
        _ => {
            manager.create(database).await?;
            if roles {
                // Closed to every role until the backup's contents are checked and granted.
                Box::pin(crate::postgres_roles::close_database(database)).await?;
            }
            let login = login.expect("a login for a server driver");
            let invocation = match driver {
                Driver::Postgres => login.pg_restore(&tools().pg_restore, database, file),
                _ => login.mysql(&tools().mysql, database)?,
            };
            let input = match driver {
                Driver::Postgres => None,
                _ => Some(file),
            };
            invocation.run(input).await
        }
    }
}

/// A tenant's own database account while `tenants:restore` replaces its database: the tenant's
/// lock in the central table, held from before the drop until the restored database is granted.
enum Held {
    /// No account of its own: the template's account, or SQLite.
    Nothing,
    /// A role per tenant on PostgreSQL; `None` when the tenant has no roles yet.
    Roles(Option<crate::postgres_roles::Dropping>),
    /// A MySQL user per tenant.
    User(crate::tenant_lock::CentralLock),
}

impl Held {
    /// Take the tenant's lock when it has, or should have, an account of its own on the server in
    /// scope.
    async fn take(config: &TenancyConfig, key: &TenantKey) -> laravel::Result<Self> {
        if crate::postgres_roles::enabled(config) {
            Ok(Self::Roles(
                Box::pin(crate::postgres_roles::before_restore(key)).await?,
            ))
        } else if crate::provisioning::uses_mysql_users(config)? {
            Ok(Self::User(
                Box::pin(crate::mysql_users::before_restore(key)).await?,
            ))
        } else {
            Ok(Self::Nothing)
        }
    }

    /// Whether the restored database is granted to PostgreSQL roles, so it's made closed.
    const fn roles(&self) -> bool {
        matches!(self, Self::Roles(_))
    }

    /// After the load (`loaded` when it succeeded): grant the restored database to the tenant's
    /// account, with every check a grant run makes, then release the lock.
    async fn release(self, key: &TenantKey, database: &str, loaded: bool) -> laravel::Result<()> {
        match self {
            Self::Roles(Some(dropping)) => Box::pin(dropping.after_restore(database, loaded)).await,
            Self::Roles(None) if loaded => {
                Box::pin(crate::postgres_roles::restored_without_roles(key, database)).await
            }
            Self::Nothing | Self::Roles(None) => Ok(()),
            Self::User(lock) => {
                let granted = if loaded {
                    Box::pin(crate::mysql_users::after_restore(key, database)).await
                } else {
                    Ok(())
                };
                lock.release().await;
                granted
            }
        }
    }
}

/// Copy `file` over the tenant's SQLite file, through a file beside it renamed into place, in
/// write-ahead-logging mode as the package creates tenant files (`VACUUM INTO` writes a backup
/// in rollback-journal mode).
#[cfg(feature = "sqlite")]
async fn sqlite_restore(file: &Path, target: &Path) -> laravel::Result<()> {
    use std::io::Read as _;
    let mut header = [0u8; 16];
    std::fs::File::open(file)
        .and_then(|mut opened| opened.read_exact(&mut header))
        .map_err(|error| failure(format!("couldn't read `{}`: {error}", file.display())))?;
    if &header != b"SQLite format 3\0" {
        return Err(failure("the backup isn't a SQLite database"));
    }
    let partial = target.with_extension(format!("restore-{}", std::process::id()));
    let cleanup = Cleanup(Some(partial.clone()));
    std::fs::copy(file, &partial)
        .and_then(|_| make_private(&partial))
        .map_err(|error| failure(format!("couldn't copy the backup: {error}")))?;
    {
        use laravel::db::sqlx::{ConnectOptions as _, Connection as _};
        let connection = laravel::db::sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&partial)
            .create_if_missing(false)
            .journal_mode(laravel::db::sqlx::sqlite::SqliteJournalMode::Wal)
            .connect()
            .await
            .map_err(|error| failure(format!("couldn't open the restored copy: {error}")))?;
        connection
            .close()
            .await
            .map_err(|error| failure(format!("couldn't close the restored copy: {error}")))?;
    }
    for suffix in ["-wal", "-shm"] {
        let mut side = target.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(side));
    }
    std::fs::rename(&partial, target).map_err(|error| {
        failure(format!(
            "couldn't move the restored file into place: {error}"
        ))
    })?;
    cleanup.keep();
    Ok(())
}

/// A consistent copy of a SQLite database, with `VACUUM INTO`, read-only and outside the
/// package's tenant connections.
#[cfg(feature = "sqlite")]
async fn sqlite_backup(source: &Path, target: &Path) -> laravel::Result<()> {
    use laravel::db::sqlx::{ConnectOptions as _, Connection as _};

    let mut connection = laravel::db::sqlx::sqlite::SqliteConnectOptions::new()
        .filename(source)
        .read_only(true)
        .connect()
        .await
        .map_err(|error| failure(format!("couldn't open the tenant's database: {error}")))?;
    let target_text = target
        .to_str()
        .ok_or_else(|| failure("the backup directory's path isn't UTF-8"))?;
    let result = laravel::db::sqlx::query("VACUUM INTO ?")
        .bind(target_text)
        .execute(&mut connection)
        .await;
    let _ = connection.close().await;
    result.map_err(|error| failure(format!("couldn't copy the tenant's database: {error}")))?;
    Ok(())
}

/// How the client tools log in: the template connection's server and account, or on a
/// registered server its admin account, with the TLS it requires.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Login {
    host: Option<String>,
    socket: Option<String>,
    port: Option<u16>,
    user: String,
    password: Option<String>,
    /// TLS settings carried over, as the tools name them.
    tls: Vec<(String, String)>,
}

impl Login {
    /// On a registered server, its admin account and the TLS it requires.
    fn from_template(config: &TenancyConfig, driver: Driver) -> laravel::Result<Self> {
        let template = crate::servers::template_config(config)
            .map_err(|_| failure("the template connection isn't defined"))?;
        let Source::Url(url) = template.source else {
            return Err(failure(
                "tenants:backup and tenants:restore need the template connection defined by a URL",
            ));
        };
        Self::from_url(&url, driver)
    }

    fn from_url(text: &str, driver: Driver) -> laravel::Result<Self> {
        let url = url::Url::parse(text).map_err(|_| failure("the template URL can't be parsed"))?;
        let mut login = Self {
            host: url
                .host_str()
                .filter(|host| !host.is_empty())
                .map(str::to_owned),
            socket: None,
            port: url.port(),
            user: decode(url.username()),
            password: url.password().map(decode),
            tls: Vec::new(),
        };
        for (name, value) in url.query_pairs() {
            let value = value.into_owned();
            match (driver, name.as_ref()) {
                (Driver::Postgres, "host") if value.starts_with('/') => login.socket = Some(value),
                (Driver::Postgres, "host") => login.host = Some(value),
                (Driver::Postgres, "user") => login.user = value,
                (Driver::Postgres, "password") => login.password = Some(value),
                (Driver::MySql | Driver::MariaDb, "socket") => login.socket = Some(value),
                (Driver::Postgres, "sslmode" | "sslrootcert" | "sslcert" | "sslkey")
                | (
                    Driver::MySql | Driver::MariaDb,
                    "ssl-mode" | "ssl-ca" | "ssl-cert" | "ssl-key",
                ) => {
                    login.tls.push((name.into_owned(), value));
                }
                _ => {}
            }
        }
        if login.user.is_empty() {
            return Err(failure("the template URL names no user"));
        }
        Ok(login)
    }

    /// The PostgreSQL connection arguments and environment: the password only in `PGPASSWORD`.
    fn postgres(&self, invocation: &mut Invocation, database: &str) {
        if let Some(host) = self.socket.as_ref().or(self.host.as_ref()) {
            invocation.arg(format!("--host={host}"));
        }
        if let Some(port) = self.port {
            invocation.arg(format!("--port={port}"));
        }
        invocation.arg(format!("--username={}", self.user));
        invocation.arg(format!("--dbname={database}"));
        invocation.arg("--no-password");
        if let Some(password) = &self.password {
            invocation.env("PGPASSWORD", password);
        }
        for (name, value) in &self.tls {
            invocation.env(&format!("PG{}", name.to_ascii_uppercase()), value);
        }
    }

    fn pg_dump(&self, program: &Path, database: &str, output: &Path) -> Invocation {
        let mut invocation = Invocation::new(program);
        invocation.arg("--format=custom");
        invocation.arg("--no-owner");
        invocation.arg("--no-privileges");
        invocation.arg_os(file_argument("--file=", output));
        self.postgres(&mut invocation, database);
        invocation
    }

    fn pg_restore(&self, program: &Path, database: &str, input: &Path) -> Invocation {
        let mut invocation = Invocation::new(program);
        invocation.arg("--no-owner");
        invocation.arg("--no-privileges");
        invocation.arg("--exit-on-error");
        invocation.arg("--single-transaction");
        self.postgres(&mut invocation, database);
        invocation.arg_os(input.as_os_str().to_owned());
        invocation
    }

    /// The MySQL connection arguments: the password only in a private option file, which must
    /// be the first argument.
    fn mysql_login(&self, invocation: &mut Invocation) -> laravel::Result<()> {
        if let Some(password) = &self.password {
            invocation.option_file(password)?;
        } else {
            // No password: never read one from the user's own option files either.
            invocation.arg("--no-defaults");
        }
        if let Some(socket) = &self.socket {
            invocation.arg(format!("--socket={socket}"));
        } else {
            invocation.arg("--protocol=TCP");
            if let Some(host) = &self.host {
                invocation.arg(format!("--host={host}"));
            }
            if let Some(port) = self.port {
                invocation.arg(format!("--port={port}"));
            }
        }
        invocation.arg(format!("--user={}", self.user));
        for (name, value) in &self.tls {
            invocation.arg(format!("--{name}={value}"));
        }
        Ok(())
    }

    /// Dump `database`, without the table `except`.
    fn mysqldump(
        &self,
        program: &Path,
        database: &str,
        output: &Path,
        except: Option<&str>,
    ) -> laravel::Result<Invocation> {
        let mut invocation = Invocation::new(program);
        self.mysql_login(&mut invocation)?;
        invocation.arg("--single-transaction");
        // No GTID statements: they'd make MySQL lock every table for the dump (`FLUSH TABLES
        // WITH READ LOCK`, which needs RELOAD), and a restore into a server with GTIDs fails on
        // them.
        invocation.arg("--set-gtid-purged=OFF");
        invocation.arg("--routines");
        invocation.arg("--triggers");
        invocation.arg("--no-tablespaces");
        invocation.arg_os(file_argument("--result-file=", output));
        if let Some(table) = except {
            invocation.arg(format!("--ignore-table={database}.{table}"));
        }
        // The database alone, without `--databases`, so the dump has no `CREATE DATABASE` or
        // `USE`: it restores into whichever database it's given.
        invocation.arg(database.to_owned());
        Ok(invocation)
    }

    fn mysql(&self, program: &Path, database: &str) -> laravel::Result<Invocation> {
        let mut invocation = Invocation::new(program);
        self.mysql_login(&mut invocation)?;
        invocation.arg("--binary-mode");
        invocation.arg("--batch");
        invocation.arg(format!("--database={database}"));
        Ok(invocation)
    }
}

fn file_argument(prefix: &str, path: &Path) -> OsString {
    let mut argument = OsString::from(prefix);
    argument.push(path.as_os_str());
    argument
}

/// `text` percent-decoded, as a URL's user and password are.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len() + 1
            && let Some(byte) = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A client tool to run: its arguments, environment, and an option file holding a password.
#[derive(Debug)]
struct Invocation {
    program: PathBuf,
    args: Vec<OsString>,
    env: Vec<(String, String)>,
    /// A private directory holding the option file, removed after the run.
    option_dir: Option<PathBuf>,
}

impl Invocation {
    fn new(program: &Path) -> Self {
        Self {
            program: program.to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            option_dir: None,
        }
    }

    fn arg(&mut self, argument: impl Into<String>) {
        self.args.push(OsString::from(argument.into()));
    }

    fn arg_os(&mut self, argument: OsString) {
        self.args.push(argument);
    }

    fn env(&mut self, name: &str, value: &str) {
        self.env.push((name.to_owned(), value.to_owned()));
    }

    /// Write `password` to an option file in a new directory only this user can read, and pass
    /// it as `--defaults-extra-file`, the first argument.
    fn option_file(&mut self, password: &str) -> laravel::Result<()> {
        use std::io::Write as _;
        let unique = format!(
            "laravel_rust_tenancy_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        );
        let directory = std::env::temp_dir().join(unique);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&directory)
            .map_err(|error| failure(format!("couldn't create a private directory: {error}")))?;
        self.option_dir = Some(directory.clone());
        let path = directory.join("client.cnf");
        let escaped = password.replace('\\', "\\\\").replace('"', "\\\"");
        let mut file = create_private(&path)
            .map_err(|error| failure(format!("couldn't write an option file: {error}")))?;
        file.write_all(format!("[client]\npassword=\"{escaped}\"\n").as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|error| failure(format!("couldn't write an option file: {error}")))?;
        self.args
            .insert(0, file_argument("--defaults-extra-file=", &path));
        Ok(())
    }

    /// Dump only `table`: its name after the database, the last argument.
    fn only(mut self, table: &str) -> Self {
        self.arg(table);
        self
    }

    fn name(&self) -> String {
        self.program.file_name().map_or_else(
            || self.program.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    /// Run the tool, with `input` as its standard input, and fail with its error output.
    async fn run(self, input: Option<&Path>) -> laravel::Result<()> {
        let name = self.name();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.stdin(match input {
            Some(path) => Stdio::from(std::fs::File::open(path).map_err(|error| {
                failure(format!("couldn't read `{}`: {error}", path.display()))
            })?),
            None => Stdio::null(),
        });
        let output = command.output().await;
        if let Some(directory) = &self.option_dir {
            let _ = std::fs::remove_dir_all(directory);
        }
        let output = output.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                failure(format!(
                    "`{}` wasn't found: install the database client tools, or set `BackupTools`",
                    self.program.display()
                ))
            } else {
                failure(format!("couldn't run `{name}`: {error}"))
            }
        })?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = {
            let trimmed = stderr.trim();
            let start = trimmed
                .char_indices()
                .rev()
                .nth(2000)
                .map_or(0, |(index, _)| index);
            trimmed[start..].to_owned()
        };
        Err(failure(format!(
            "`{name}` failed ({}): {tail}",
            output.status
        )))
    }
}

impl Drop for Invocation {
    fn drop(&mut self) {
        if let Some(directory) = self.option_dir.take() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backup `VACUUM INTO` wrote is in rollback-journal mode; restored, it's in WAL mode as
    /// a new tenant file is, before any tenant connection opens it.
    #[cfg(feature = "sqlite")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_restored_sqlite_file_is_in_wal_mode() {
        use laravel::db::sqlx::{ConnectOptions as _, Connection as _};

        let dir =
            std::env::temp_dir().join(format!("tenancy_test_restore_wal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (source, backup, target) = (
            dir.join("source.sqlite"),
            dir.join("backup.sqlite"),
            dir.join("target.sqlite"),
        );
        let mut connection = laravel::db::sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&source)
            .create_if_missing(true)
            .journal_mode(laravel::db::sqlx::sqlite::SqliteJournalMode::Wal)
            .connect()
            .await
            .unwrap();
        laravel::db::sqlx::raw_sql("CREATE TABLE notes (id INTEGER PRIMARY KEY)")
            .execute(&mut connection)
            .await
            .unwrap();
        connection.close().await.unwrap();
        sqlite_backup(&source, &backup).await.unwrap();
        let versions = |path: &Path| std::fs::read(path).unwrap()[18..20].to_vec();
        assert_eq!(
            versions(&backup),
            [1, 1],
            "VACUUM INTO writes rollback-journal mode"
        );

        sqlite_restore(&backup, &target).await.unwrap();
        assert_eq!(versions(&target), [2, 2], "restored in WAL mode");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("target") && name != "target.sqlite")
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn all_text(invocation: &Invocation) -> String {
        invocation
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn postgres_passwords_go_in_the_environment_only() {
        let login = Login::from_url(
            "postgres://admin:s%3Acr%40t@db.internal:6543/app?sslmode=require",
            Driver::Postgres,
        )
        .unwrap();
        assert_eq!(login.password.as_deref(), Some("s:cr@t"));
        let dump = login.pg_dump(
            Path::new("pg_dump"),
            "tenancy_acme",
            Path::new("/b/acme.pgdump"),
        );
        let args = all_text(&dump);
        assert!(
            !args.contains("s:cr@t") && !args.contains("s%3Acr%40t"),
            "{args}"
        );
        assert!(
            args.contains("--host=db.internal") && args.contains("--port=6543"),
            "{args}"
        );
        assert!(args.contains("--username=admin") && args.contains("--dbname=tenancy_acme"));
        assert!(dump.env.contains(&("PGPASSWORD".into(), "s:cr@t".into())));
        assert!(dump.env.contains(&("PGSSLMODE".into(), "require".into())));
    }

    #[test]
    fn mysql_passwords_go_in_a_private_option_file_only() {
        let login = Login::from_url(
            "mysql://admin:p%22w%5C@127.0.0.1:3307/app?ssl-mode=REQUIRED",
            Driver::MySql,
        )
        .unwrap();
        let dump = login
            .mysqldump(
                Path::new("mysqldump"),
                "tenancy_acme",
                Path::new("/b/acme.sql"),
                Some("tenant_provisioning"),
            )
            .unwrap();
        let args = all_text(&dump);
        assert!(!args.contains("p\"w") && !args.contains("%22"), "{args}");
        assert!(args.starts_with("--defaults-extra-file="), "{args}");
        assert!(args.contains("--ssl-mode=REQUIRED") && args.ends_with("tenancy_acme"));
        assert!(
            args.contains("--ignore-table=tenancy_acme.tenant_provisioning"),
            "{args}"
        );
        let directory = dump.option_dir.clone().unwrap();
        let file = directory.join("client.cnf");
        let contents = std::fs::read_to_string(&file).unwrap();
        assert_eq!(contents, "[client]\npassword=\"p\\\"w\\\\\"\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let mode = std::fs::metadata(&directory).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        drop(dump);
        assert!(!directory.exists(), "the option file outlived its run");
    }

    #[test]
    fn without_a_password_mysql_reads_no_option_files() {
        let login = Login::from_url("mysql://reader@127.0.0.1/app", Driver::MySql).unwrap();
        let restore = login.mysql(Path::new("mysql"), "tenancy_acme").unwrap();
        assert!(all_text(&restore).starts_with("--no-defaults"));
        assert!(restore.option_dir.is_none());
    }

    #[test]
    fn a_url_without_a_user_is_refused() {
        assert!(Login::from_url("postgres://localhost/app", Driver::Postgres).is_err());
    }
}
