//! Back up and restore tenant databases: `tenants:backup` and `tenants:restore`.
//!
//! **`tenants:restore` is experimental.** It drops and recreates the tenant's database, and has not had an independent review. `tenants:backup` is not.
//!
//! In database-per-tenant mode only. Each backup is one file, `{key}.pgdump` (PostgreSQL, from
//! `pg_dump --format=custom`), `{key}.sql` (MySQL, from `mysqldump`) or `{key}.sqlite` (SQLite,
//! from `VACUUM INTO`), and a manifest beside it, `{file}.manifest`: the tenant's key, the driver,
//! the file's size and SHA-256, the database identity and the server, encrypted with the
//! application's key. `tenants:restore` restores only a file whose manifest decrypts with that
//! key and matches it, for the tenant it names, of the tenant's database as it is now, so it
//! refuses a file another application made, a file that was altered, one tenant's backup given
//! for another, and a backup of a database the tenant no longer has, before anything is dropped.
//! On PostgreSQL it loads into a scratch database and swaps it in only once its marker is
//! checked; on MySQL, which can't rename a database, a load that fails part-way is finished by
//! running the restore again.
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
//! (`0600`), before the tools write to them; keep them as you keep the database. Anyone with the application's key can make a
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
use crate::drop_lock::{DropLock, Shown, Wanted};
use crate::selection::{Selection, Targets};
#[cfg(feature = "sqlite")]
use crate::session::SqliteOpen;
use crate::{StoredIdentity, TenancyConfig, TenantEntry, TenantKey, Tenants};

/// The manifest format this version writes. It reads this one and 1, which recorded no identity
/// or server (before 0.2.0-beta.3).
const FORMAT: u32 = 2;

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
    /// The identity the backed-up database's marker carried, if any (format 2).
    #[serde(default)]
    identity: Option<String>,
    /// The registered server it was on, `None` for the default server (format 2).
    #[serde(default)]
    server: Option<String>,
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
    #[command(flatten)]
    selection: Selection,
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
        if self.selection.picks() {
            let keys = self
                .selection
                .named()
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
        } else {
            let mut walk = Targets::new(&tenants, &self.selection).await?;
            while let Some(chunk) = walk.next_chunk().await? {
                for entry in chunk {
                    let result = Box::pin(backup(&entry, &self.to)).await;
                    record(console, entry.key(), result);
                }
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
        if let Err(error) = refuse_schema(&entry) {
            console.error(format!("{key}: {error}"));
            return Ok(1);
        }

        // On the tenant's server: its database, the server's admin account, and the tenant's
        // own account there.
        let place = entry.placement().clone();
        let restored = Box::pin(crate::placement::scoped(&place, async {
            Box::pin(restore(&tenants, entry, &self.from, &config)).await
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

/// A backup is of a whole database, and a restore puts a new one in the tenant's place.
fn refuse_schema(entry: &TenantEntry) -> laravel::Result<()> {
    if entry.placement().is_schema() {
        return Err(failure(
            "the tenant has a schema in the central database, which the central database's own \
             backup holds; `pg_dump --schema` takes it alone",
        ));
    }
    Ok(())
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

#[cfg(all(unix, feature = "sqlite"))]
fn make_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(all(not(unix), feature = "sqlite"))]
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
    refuse_schema(entry)?;
    Box::pin(crate::placement::scoped(
        entry.placement(),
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
    // Only a database shown to be the tenant's is read. Its identity goes in the manifest, so a
    // restore refuses the backup once the tenant's database has been replaced.
    let identity = Box::pin(crate::provisioning::check_owned(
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
    // Made new, readable by its owner only, before the tool writes a byte to it, under a name
    // no one can guess in advance.
    let partial = directory.join(format!(
        ".{key}.{}.partial-{}",
        extension(driver),
        laravel::str::random(16)
    ));
    create_private(&partial)
        .map_err(|error| failure(format!("couldn't create the backup file: {error}")))?;
    let cleanup = Cleanup(Some(partial.clone()));

    Box::pin(dump(&manager, &config, key, &database, directory, &partial)).await?;

    let (bytes, sha256) = sha256(&partial)?;
    let sealed = laravel::crypt::encrypt(Manifest {
        format: FORMAT,
        tenant: key.to_string(),
        driver: driver_name(driver).to_owned(),
        bytes,
        sha256,
        identity,
        server: crate::servers::current_name(),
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

/// Dump tenant `key`'s `database` into `partial`, an empty private file in `directory`.
async fn dump(
    manager: &AnyDatabaseManager,
    config: &TenancyConfig,
    key: &TenantKey,
    database: &str,
    directory: &Path,
    partial: &Path,
) -> laravel::Result<()> {
    let driver = manager.driver();
    match manager {
        #[cfg(feature = "sqlite")]
        AnyDatabaseManager::Sqlite(sqlite) => {
            sqlite_backup(&sqlite.path(database)?, partial).await?;
        }
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                unreachable_patterns,
                reason = "a server driver's arm, in a SQLite-only build"
            )
        )]
        _ => {
            let login = Login::from_template(config, driver)?;
            if driver == Driver::Postgres {
                login
                    .pg_dump(&tools().pg_dump, database, partial)
                    .run(None)
                    .await?;
            } else {
                // As the tenant's own account when it has one and is the definer of everything
                // in its database: only a routine's definer may read it (`mysqldump --routines`),
                // and the admin account isn't one.
                let login = Box::pin(mysql_dumper(config, key, database, login)).await?;
                // The marker table last, so a restore loads it after everything else: until then
                // the database has the marker the restore wrote, and requests for the tenant are
                // refused instead of seeing it half loaded.
                login
                    .mysqldump(&tools().mysqldump, database, partial, Some(MARKER))?
                    .run(None)
                    .await?;
                let marker = directory.join(format!(
                    ".{key}.marker.partial-{}",
                    laravel::str::random(16)
                ));
                create_private(&marker).map_err(|error| {
                    failure(format!("couldn't create the backup file: {error}"))
                })?;
                let marker_cleanup = Cleanup(Some(marker.clone()));
                login
                    .mysqldump(&tools().mysqldump, database, &marker, None)?
                    .only(MARKER)
                    .run(None)
                    .await?;
                append(&marker, partial)?;
                drop(marker_cleanup);
            }
        }
    }
    Ok(())
}

/// The tables and other objects of the PostgreSQL `database`, as `pg_dump` writes them, without rows,
/// owners, privileges or the tables named `except`.
#[cfg(feature = "postgres")]
pub(crate) async fn postgres_schema(
    config: &TenancyConfig,
    database: &str,
    except: &[&str],
) -> laravel::Result<String> {
    let file = std::env::temp_dir().join(format!(
        "laravel_rust_tenancy_schema_{}",
        laravel::str::random(16)
    ));
    create_private(&file)
        .map_err(|error| failure(format!("couldn't create a temporary file: {error}")))?;
    let cleanup = Cleanup(Some(file.clone()));
    let login = Login::from_template(config, Driver::Postgres)?;
    let mut invocation = Invocation::new(&tools().pg_dump);
    invocation.arg("--format=plain");
    invocation.arg("--schema-only");
    invocation.arg("--no-owner");
    invocation.arg("--no-privileges");
    for table in except {
        invocation.arg(format!("--exclude-table=*.{table}"));
    }
    invocation.arg_os(file_argument("--file=", &file));
    login.postgres(&mut invocation, database);
    invocation.run(None).await?;
    let sql = std::fs::read_to_string(&file)
        .map_err(|error| failure(format!("couldn't read the dump: {error}")))?;
    drop(cleanup);
    Ok(sql)
}

/// Who `mysqldump` logs in as for tenant `key`: with per-tenant users, the tenant's own account
/// when it has one and every view, routine, trigger and event in `database` has it as definer;
/// otherwise `admin`, the template's account.
async fn mysql_dumper(
    config: &TenancyConfig,
    key: &TenantKey,
    database: &str,
    admin: Login,
) -> laravel::Result<Login> {
    if !crate::provisioning::uses_mysql_users(config)? {
        return Ok(admin);
    }
    let Some(credentials) = crate::tenant_users::credentials(key).await? else {
        return Ok(admin);
    };
    if !Box::pin(crate::tenant_users::definers::foreign(key, database))
        .await?
        .is_empty()
    {
        // An adopted tenant `tenants:db-users` hasn't made its objects its own yet.
        return Ok(admin);
    }
    Ok(admin.as_account(credentials.username, credentials.password))
}

/// The marker table, loaded last on MySQL.
const MARKER: &str = crate::provisioning::TABLE;

/// Where a restore on MySQL loads the backup's marker, before it takes the place of the one the
/// restore wrote.
#[cfg(any(feature = "mysql", test))]
const LOADED_MARKER: &str = "tenant_provisioning_loaded";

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
fn verified(file: &Path, key: &TenantKey, driver: Driver) -> laravel::Result<Manifest> {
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
    if !(1..=FORMAT).contains(&manifest.format) {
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
    Ok(manifest)
}

/// Fail unless `manifest`'s backup is of the database `entry` is served now: the identity
/// stored for the tenant (when it tracks identities) and the server it names.
fn check_current(entry: &TenantEntry, manifest: &Manifest) -> laravel::Result<()> {
    let key = entry.key();
    if manifest.server.as_deref() != entry.database_server() {
        let place = |server: Option<&str>| {
            server.map_or_else(
                || "the default server".to_owned(),
                |name| format!("the server `{name}`"),
            )
        };
        return Err(failure(format!(
            "the backup was taken on {}, but tenant `{key}` is on {}",
            place(manifest.server.as_deref()),
            place(entry.database_server())
        )));
    }
    match entry.database_identity() {
        StoredIdentity::Untracked => Ok(()),
        StoredIdentity::NotStored => Err(failure(format!(
            "tenant `{key}` has no database identity stored, so no backup is shown to be of its \
             database"
        ))),
        StoredIdentity::Stored(stored) if manifest.identity.as_deref() == Some(stored) => Ok(()),
        StoredIdentity::Stored(stored) => Err(failure(match &manifest.identity {
            Some(identity) => format!(
                "the backup is of the database with identity `{identity}`, but tenant `{key}`'s \
                 is `{stored}`: it was taken before the tenant's database was replaced"
            ),
            None => format!(
                "the backup records no database identity (it was made before 0.2.0-beta.3, or \
                 from a database without one), so it isn't shown to be of tenant `{key}`'s \
                 database `{stored}`; take a new backup"
            ),
        })),
    }
}

/// What follows the prefix in the name of a database that a restore keeps something in.
pub(crate) const KEPT: &str = "Restore_";

/// The table a restore on MySQL notes the tenant's maintenance state in, in a database of its own.
#[cfg(feature = "mysql")]
pub(crate) const NOTE: &str = "tenancy_restore_note";

/// Whether a tenant is down for maintenance, and how, when that's known.
type State = Option<Option<crate::maintenance::Maintenance>>;

/// How the names begin of what restores of tenant `key` keep: see [`scratch_name`]. On MySQL it's
/// the whole name of the database with the [note](NOTE).
fn kept_name(config: &TenancyConfig, key: &TenantKey) -> String {
    use std::fmt::Write as _;
    let digest = sha2::Sha256::digest(key.as_str().as_bytes());
    let mut hex = String::new();
    for byte in &digest[..6] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("{}{KEPT}{hex}", config.database_prefix)
}

/// The scratch database a PostgreSQL restore of tenant `key` loads into, and how the names of all
/// of the tenant's start: under the prefix, with a name no tenant key gives (keys have no
/// capitals). The start finds what an earlier restore left, one by 0.4 included: its names had
/// more of the digest and nothing else. The rest is this restore's own, so whatever a restore that
/// lost the lock still does with its copy, it does to no other's.
fn scratch_name(config: &TenancyConfig, key: &TenantKey) -> laravel::Result<(String, String)> {
    let start = kept_name(config, key);
    let name = format!("{start}{}", laravel::str::random(4));
    if name.len() > crate::driver::max_database_name_len(Driver::Postgres) {
        return Err(failure(format!(
            "the database prefix is too long for a restore's scratch database name `{name}`"
        )));
    }
    Ok((start, name))
}

/// Replace `entry`'s database with `file`, under the database's
/// [drop lock](crate::drop_lock) from the first check to the end: a second restore, or anything
/// else that drops the tenant's database, waits or refuses, and neither takes the other's scratch
/// database or drops what the other made.
async fn restore(
    tenants: &Tenants,
    entry: TenantEntry,
    file: &Path,
    config: &TenancyConfig,
) -> laravel::Result<String> {
    let database = crate::driver::database_name(config, entry.key())?;
    let manager = AnyDatabaseManager::from_config()?;
    // The file first: hashing it can take a while, and nothing waits for a file that won't do.
    let manifest = verified(file, entry.key(), manager.driver())?;
    // A database the configuration protects, such as the central one, is never replaced.
    Box::pin(crate::protected::refuse(config, &database)).await?;
    let mut lock = Box::pin(DropLock::take(config, &manager, &database)).await?;
    let restored = async {
        // Read again: another command may have replaced the database while this waited.
        let now = tenants.find(entry.key()).await?;
        let entry = now
            .filter(|now| now.placement() == entry.placement())
            .ok_or_else(|| {
                failure(format!(
                    "tenant `{}`'s row was deleted, or names another server or database now. Nothing was \
                     replaced",
                    entry.key()
                ))
            })?;
        let target = Target {
            tenants,
            entry: &entry,
            config,
            database: &database,
            manager: &manager,
        };
        Box::pin(restore_locked(target, file, &manifest, &mut lock)).await
    }
    .await;
    lock.release().await;
    restored
}

/// What a restore replaces.
#[derive(Clone, Copy)]
struct Target<'a> {
    tenants: &'a Tenants,
    entry: &'a TenantEntry,
    config: &'a TenancyConfig,
    database: &'a str,
    manager: &'a AnyDatabaseManager,
}

impl<'a> Target<'a> {
    /// Whose database is put back.
    const fn wanted(self) -> Wanted<'a> {
        Wanted {
            tenants: self.tenants,
            entry: self.entry,
        }
    }
}

/// Replace the tenant's database with `file`, then check the tenant can be entered.
///
/// Everything that can be checked is checked before the tenant's database is touched: the
/// manifest, the backup's identity and server against the tenant's, the live database's
/// marker, and on MySQL who can load the dump. Then:
///
/// - **PostgreSQL** loads the backup into a scratch database and checks its marker carries the
///   tenant's identity; only then is the live database dropped and the scratch one renamed into
///   its place. A failed load leaves the live database as it was.
/// - **SQLite** copies the backup beside the live file and renames it into place.
/// - **MySQL** can't rename a database. It drops the live database, makes it again with a
///   `provisioning` marker carrying the tenant's identity, and loads the dump as the account
///   that defined its objects: the tenant's own (with per-tenant users) or the admin account.
///   A load that fails after the drop leaves that marker, so the tenant is refused, not served
///   half loaded, and running the restore again finishes it. The dump's own marker is loaded
///   beside it, and takes its place last.
///
/// The tenant keeps the maintenance state it had, which is in the database that's replaced. So
/// what takes its place has that state from the start, and the next restore finds it when this one
/// stops in between: in the scratch database, or on MySQL in a database of its own.
#[expect(
    clippy::too_many_lines,
    reason = "one sequence of checks and steps, each commented, in the order they must run"
)]
async fn restore_locked(
    target: Target<'_>,
    file: &Path,
    manifest: &Manifest,
    lock: &mut DropLock,
) -> laravel::Result<String> {
    let Target {
        entry,
        config,
        database,
        manager,
        ..
    } = target;
    let key = entry.key();
    let driver = manager.driver();

    // Everything is checked before anything is dropped.
    let login = match driver {
        Driver::Sqlite => None,
        _ => Some(Login::from_template(config, driver)?),
    };

    // A database that isn't shown to be the tenant's is never replaced.
    let exists = manager.exists(database).await?;
    // Except one with nothing in it, which a restore on MySQL leaves when it stops before the new
    // database has its marker. The backup must still be of the tenant's stored identity, below.
    let unused = exists && left_unused(target).await?;
    let shown = Shown {
        identity: if exists && !unused {
            Box::pin(crate::provisioning::check_owned(
                key,
                database,
                Some(entry.database_identity()),
                "tenants:restore",
            ))
            .await?
        } else {
            None
        },
        dropping: false,
    };
    // The backup is of the tenant's database as it is now, on its server.
    check_current(entry, manifest)?;
    // On MySQL, who loads the dump: the account its objects name as definer.
    let (mysql_login, marker) = match (driver, &login) {
        (Driver::MySql | Driver::MariaDb, Some(admin)) => {
            let dump = read_dump(file)?;
            if dump.marker.is_none() {
                return Err(failure(format!(
                    "the backup `{}` has no `{MARKER}` table, so the tenant's database couldn't be \
                     served from it: nothing was dropped",
                    file.display()
                )));
            }
            let admin = admin.clone();
            let loader = mysql_loader(config, key, database, exists, &dump.definers, admin);
            (Some(Box::pin(loader).await?), dump.marker)
        }
        _ => (login.clone(), None),
    };
    let scratch = match driver {
        Driver::Postgres => Some(scratch_name(config, key)?),
        _ => None,
    };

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
    let held = Box::pin(Held::take(config, key)).await?;
    // The tenant keeps the maintenance state it has now, not the backup's. If it can't be read,
    // the backup's state stands.
    let mut before: State = None;
    let mut replaced = Replaced::No;
    let loaded = async {
        if let Some((start, scratch)) = &scratch {
            // PostgreSQL: into the scratch database, checked, then swapped in.
            // With the tenant's own gone, the state is in the copy the stopped one was to put in
            // place, which stays until this one's copy has it.
            let left = if exists {
                None
            } else {
                Box::pin(kept_scratch(target, start)).await?
            };
            let keep = left.as_ref().map(|(left, _)| left.as_str());
            drop_scratches(manager, start, keep, lock).await?;
            let oid = lock
                .during(Box::pin(load_scratch(
                    manager,
                    scratch,
                    file,
                    login.as_ref(),
                    entry,
                )))
                .await?;
            let again = left.is_some();
            before = if exists {
                crate::maintenance::status(entry).await.ok()
            } else {
                left.map(|(_, state)| state)
            };
            if let Some(state) = &before {
                Box::pin(put_state(scratch, state.as_ref())).await?;
            }
            if again {
                drop_scratches(manager, start, Some(scratch), lock).await?;
            }
            forget();
            if exists {
                // A restore that ran while the lock was lost has dropped this one's copy.
                if scratch_oid(manager, scratch).await? != Some(oid) {
                    return Err(failure(format!(
                        "the scratch database `{scratch}` this restore loaded is gone"
                    )));
                }
                replaced = Replaced::Unknown;
                Box::pin(lock.drop_database(manager, &shown)).await?;
                replaced = Replaced::Overtaken;
                Box::pin(still_ours(target, lock)).await?;
            }
            replaced = Replaced::Yes;
            let renamed = Box::pin(rename_restored(target, scratch, oid, lock)).await;
            if renamed.is_err()
                && (scratch_oid(manager, scratch).await.ok().flatten() != Some(oid)
                    || lock
                        .keep_for(config, manager, target.wanted())
                        .await
                        .is_err())
            {
                replaced = Replaced::Overtaken;
            }
            renamed
        } else {
            if exists && !unused {
                before = crate::maintenance::status(entry).await.ok();
            }
            if !matches!(before, Some(Some(_)))
                && (!exists || unused || !Box::pin(may_be_anothers(target)).await)
            {
                // A restore that was stopped dropped the tenant's own, and noted its state. What
                // it made instead says nothing, unless the tenant was taken down since.
                before = Box::pin(noted_state(target))
                    .await?
                    .or_else(|| before.take());
            } else if exists && let Some(state) = &before {
                Box::pin(note_state(target, state.as_ref(), lock)).await?;
            }
            forget();
            if exists && driver != Driver::Sqlite {
                replaced = Replaced::Unknown;
                Box::pin(lock.drop_database(manager, &shown)).await?;
                replaced = Replaced::Overtaken;
                Box::pin(still_ours(target, lock)).await?;
            }
            replaced = Replaced::Yes;
            let identity = manifest.identity.as_deref();
            let loaded = Box::pin(load_in_place(
                target,
                file,
                (mysql_login.as_ref(), marker),
                (identity, &before),
                lock,
            ))
            .await;
            if loaded.is_err()
                && (!lock.is_held().await
                    || lock
                        .keep_for(config, manager, target.wanted())
                        .await
                        .is_err()
                    || Box::pin(may_be_anothers(target)).await)
            {
                replaced = Replaced::Overtaken;
            }
            loaded
        }
    }
    .await;
    forget();
    let granted = Box::pin(held.release(key, database, loaded.is_ok())).await;
    if let Err(error) = loaded {
        let undone = granted.err().map_or_else(String::new, |undone| {
            format!("; and its account's preparation couldn't be undone ({undone})")
        });
        // Gone before this restore's drop, or with it: either way nothing is as it was, and the
        // tenant may have been removed.
        if replaced == Replaced::Unknown
            && scratch.is_some()
            && matches!(manager.exists(database).await, Ok(false))
        {
            replaced = Replaced::Overtaken;
        }
        // Its failed load drops its copy, unless the connection is what failed.
        let unfinished = match &scratch {
            Some((_, scratch))
                if replaced == Replaced::No
                    && !matches!(manager.exists(scratch).await, Ok(false)) =>
            {
                format!(
                    ". An unfinished copy of the backup may be left in the database `{scratch}`, \
                     which goes with the tenant's next restore, or with the tenant"
                )
            }
            _ => String::new(),
        };
        // A tenant that was removed has no next restore, so the copy goes now, if it can.
        let copy = match scratch {
            Some((_, scratch))
                if replaced != Replaced::Overtaken
                    || drop_copy(target, &scratch).await.is_err() =>
            {
                format!(
                    ". The backup is loaded in the scratch database `{scratch}`, which the next \
                     restore of the tenant drops"
                )
            }
            _ => String::new(),
        };
        return Err(failure(if replaced == Replaced::Unknown {
            format!(
                "{error}. If the tenant's database is still there, it's as it was: nothing was \
                 loaded into it. Run the restore again{copy}{undone}"
            )
        } else if replaced == Replaced::Overtaken {
            format!(
                "{error}. The tenant's old database is gone, and this restore didn't put the \
                 backup in its place. Another command may have removed the tenant or made its \
                 database: check the tenant before running the restore again{copy}{undone}"
            )
        } else if replaced == Replaced::Yes && driver == Driver::MySql {
            format!(
                "{error}. The tenant's database was dropped and is partly loaded; its marker \
                 says `provisioning`, so its requests are refused. Run the restore again to \
                 finish it{undone}"
            )
        } else if replaced == Replaced::Yes && driver == Driver::Postgres {
            format!(
                "{error}. The tenant's database was dropped, and the backup is loaded in the \
                 scratch database; run the restore again to finish it{undone}"
            )
        } else if exists {
            format!(
                "{error}. Nothing was replaced: the tenant's database is as it was{unfinished}\
                 {undone}"
            )
        } else {
            format!(
                "{error}. Nothing was put in its place: the tenant has no database, and had none \
                 when this restore began{undone}"
            )
        }));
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

/// Who loads a MySQL dump for tenant `key`, checked before anything is dropped: every
/// `DEFINER` the dump names must be one account, and one that can make objects with itself as
/// definer here. The tenant's own (with per-tenant users and a stored account), or the admin
/// account (the template's user, compared by name), which `tenants:db-users` and the restore's
/// grant step then make the tenant's own. A dump with no definers loads as the tenant's account
/// when it has one.
async fn mysql_loader(
    config: &TenancyConfig,
    key: &TenantKey,
    database: &str,
    exists: bool,
    definers: &std::collections::BTreeSet<String>,
    admin: Login,
) -> laravel::Result<Login> {
    let tenant = if crate::provisioning::uses_mysql_users(config)? {
        crate::tenant_users::credentials(key).await?
    } else {
        None
    };
    let own = tenant
        .as_ref()
        .map(|credentials| format!("{}@{}", credentials.username, config.mysql_tenant_user_host));
    let admin_user = admin.user.clone();
    let all_own = !definers.is_empty()
        && own
            .as_ref()
            .is_some_and(|own| definers.iter().all(|definer| definer == own));
    let all_admin = !definers.is_empty()
        && definers.iter().all(|definer| {
            definer
                .split_once('@')
                .is_some_and(|(user, _)| user == admin_user)
        });
    let use_tenant = match (&tenant, definers.is_empty()) {
        (Some(_), true) => true,
        (_, false) if all_own => true,
        (_, false) if all_admin => false,
        (None, true) => false,
        (_, false) => {
            let named = definers.iter().cloned().collect::<Vec<_>>().join("`, `");
            return Err(failure(format!(
                "the dump's views, routines or triggers are defined by `{named}`, which isn't \
                 one account that can load them here ({}the admin account `{admin_user}`): \
                 nothing was dropped",
                own.as_ref().map_or_else(String::new, |own| format!(
                    "the tenant's account `{own}`, or "
                ))
            )));
        }
    };
    if !use_tenant {
        return Ok(admin);
    }
    let Some(credentials) = tenant else {
        return Ok(admin);
    };
    // Its stored password logs in, checked while the live database is still there.
    if exists {
        Box::pin(crate::tenant_users::prove(key, database)).await?;
    }
    Ok(admin.as_account(credentials.username, credentials.password))
}

/// What a restore must know of a `mysqldump` file before it loads it.
#[derive(Default)]
struct Dump {
    /// Every `DEFINER` it names, as `user@host`, outside its data.
    definers: std::collections::BTreeSet<String>,
    /// Where the marker's table begins: the last statement that drops it, since a backup has it
    /// after every other.
    marker: Option<u64>,
}

/// Where in a `mysqldump` file its reader is, as the `mysql` client that loads it sees it. Between
/// `DELIMITER ;;` and `DELIMITER ;` are routines, triggers and events, whose text is the
/// application's: a line there that looks like one of the dump's may be in a string or a comment.
#[derive(Default)]
struct Client {
    in_body: bool,
    /// What it's inside of: the string or name with this quote, or [`COMMENT`].
    inside: Option<u8>,
    /// Whether a statement has begun that no `;;` has ended.
    begun: bool,
    /// Whether `sql_mode` has `NO_BACKSLASH_ESCAPES`.
    no_escapes: bool,
}

/// [`Client::inside`] a comment that began with `/*`.
const COMMENT: u8 = b'*';

impl Client {
    /// Read `line`. Returns whether it's in the text of a routine, trigger or event.
    fn in_body(&mut self, line: &[u8]) -> bool {
        if !self.begun && self.inside.is_none() {
            let sets = b"SET sql_mode ";
            if line.starts_with(b"/*!") && line.windows(sets.len()).any(|at| at == sets) {
                let mode = b"NO_BACKSLASH_ESCAPES";
                self.no_escapes = line.windows(mode.len()).any(|at| at == mode);
            }
            match line {
                b"DELIMITER ;;" => {
                    self.in_body = true;
                    return true;
                }
                b"DELIMITER ;" => {
                    self.in_body = false;
                    return true;
                }
                _ => {}
            }
        }
        if self.in_body {
            self.read(line);
        }
        self.in_body
    }

    fn read(&mut self, line: &[u8]) {
        let mut at = 0;
        while let Some(&byte) = line.get(at) {
            let rest = &line[at..];
            if self.inside == Some(COMMENT) {
                if rest.starts_with(b"*/") {
                    self.inside = None;
                    at += 1;
                }
            } else if let Some(quote) = self.inside {
                if byte == b'\\' && quote != b'`' && !self.no_escapes {
                    at += 1;
                } else if byte == quote {
                    // A doubled one closes it and opens it again.
                    self.inside = None;
                }
            } else if rest.starts_with(b";;") {
                self.begun = false;
                at += 1;
            } else if byte == b'#'
                || (rest.starts_with(b"--") && rest.get(2).is_none_or(u8::is_ascii_whitespace))
            {
                return;
            } else if rest.starts_with(b"/*") && !matches!(rest.get(2), Some(b'!' | b'+')) {
                self.inside = Some(COMMENT);
                at += 1;
            } else {
                if matches!(byte, b'\'' | b'"' | b'`') {
                    self.inside = Some(byte);
                }
                self.begun |= !byte.is_ascii_whitespace();
            }
            at += 1;
        }
    }
}

/// Read a `mysqldump` file. A `DEFINER=` the dump writes that can't be read is refused.
fn read_dump(file: &Path) -> laravel::Result<Dump> {
    use std::io::BufRead as _;
    let reader = std::io::BufReader::new(
        std::fs::File::open(file)
            .map_err(|error| failure(format!("couldn't read `{}`: {error}", file.display())))?,
    );
    let mut found = Dump::default();
    let drops_marker = format!("DROP TABLE IF EXISTS `{MARKER}`;");
    let mut next = 0u64;
    let mut client = Client::default();
    for line in reader.split(b'\n') {
        let line =
            line.map_err(|error| failure(format!("couldn't read `{}`: {error}", file.display())))?;
        let at = next;
        next += line.len() as u64 + 1;
        if !client.in_body(&line) && line == drops_marker.as_bytes() {
            found.marker = Some(at);
            continue;
        }
        // Rows: one `INSERT` a line, whatever they hold.
        if line.starts_with(b"INSERT INTO ") {
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let mut rest = text.as_ref();
        while let Some(at) = rest.find("DEFINER=") {
            rest = &rest[at + "DEFINER=".len()..];
            let (definer, used) =
                crate::tenant_users::definers::parse_definer(rest).ok_or_else(|| {
                    failure("the dump has a `DEFINER` clause this version can't read")
                })?;
            found.definers.insert(definer);
            rest = &rest[used..];
        }
    }
    Ok(found)
}

/// What the `mysql` client is given to load: `file` up to where its marker's table begins, at
/// `marker`, and then `rest`, with that table under another name.
struct Script<'a> {
    file: &'a Path,
    marker: u64,
    rest: Vec<u8>,
}

/// `file`, with the marker's table at `marker` loaded as [`LOADED_MARKER`].
#[cfg(any(feature = "mysql", test))]
fn marker_apart(file: &Path, marker: Option<u64>) -> laravel::Result<Script<'_>> {
    use std::io::{Read as _, Seek as _};
    let marker = marker.ok_or_else(|| {
        failure(format!(
            "the backup `{}` has no `{MARKER}` table",
            file.display()
        ))
    })?;
    let mut rest = Vec::new();
    std::fs::File::open(file)
        .and_then(|mut opened| {
            opened.seek(std::io::SeekFrom::Start(marker))?;
            opened.read_to_end(&mut rest)
        })
        .map_err(|error| failure(format!("couldn't read `{}`: {error}", file.display())))?;
    Ok(Script {
        file,
        marker,
        rest: rename_marker(&rest),
    })
}

/// The statements `mysqldump` writes for the marker's table, for [`LOADED_MARKER`] instead: its
/// names, and those of its constraints, which are unique in the database. Its row is left as it
/// is, and so is everything after the table.
#[cfg(any(feature = "mysql", test))]
fn rename_marker(dumped: &[u8]) -> Vec<u8> {
    let (name, loaded) = (format!("`{MARKER}"), format!("`{LOADED_MARKER}"));
    let mut renamed = Vec::with_capacity(dumped.len() + 256);
    let mut inside = true;
    for line in dumped.split_inclusive(|byte| *byte == b'\n') {
        if !inside {
            renamed.extend_from_slice(line);
            continue;
        }
        let names = if line.starts_with(b"INSERT INTO ") {
            1
        } else {
            usize::MAX
        };
        let mut rest = line;
        for _ in 0..names {
            let Some(at) = rest
                .windows(name.len())
                .position(|found| found == name.as_bytes())
            else {
                break;
            };
            renamed.extend_from_slice(&rest[..at]);
            renamed.extend_from_slice(loaded.as_bytes());
            rest = &rest[at + name.len()..];
        }
        renamed.extend_from_slice(rest);
        inside = !line.starts_with(b"UNLOCK TABLES;");
    }
    renamed
}

/// Whether a restore dropped the tenant's database.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Replaced {
    /// Not yet.
    No,
    /// It tried, and the server may or may not have.
    Unknown,
    /// Yes, and then it stopped: the lock was lost, and another command may have gone on.
    Overtaken,
    /// Yes, or there was none.
    Yes,
}

/// Whether the tenant's database, which exists, is one a restore on MySQL made and never marked:
/// there's nothing in it, so nothing is lost with it. Not when the tenant's row has a place for an
/// identity and stores none: then no backup is shown to be the tenant's either.
#[allow(clippy::unused_async, reason = "awaits only with the `mysql` feature")]
async fn left_unused(target: Target<'_>) -> laravel::Result<bool> {
    match target.manager {
        #[cfg(feature = "mysql")]
        AnyDatabaseManager::MySql(mysql) => Ok(!matches!(
            target.entry.database_identity(),
            StoredIdentity::NotStored
        ) && mysql.is_unused(target.database).await?),
        #[allow(
            unreachable_patterns,
            reason = "the MySQL arm, in a build with only that driver"
        )]
        _ => Ok(false),
    }
}

/// After a load failed on MySQL: whether the database may be another command's by now, made while
/// the lock was lost. This restore's own has the marker it wrote, which says `provisioning`, or
/// none yet. Anything else, or a marker that can't be read, may be a tenant that's served, whose
/// user mustn't be told to restore over what it has written since.
#[allow(clippy::unused_async, reason = "awaits only with the `mysql` feature")]
async fn may_be_anothers(target: Target<'_>) -> bool {
    #[cfg(feature = "mysql")]
    use crate::provisioning::Readiness;

    match target.manager {
        #[cfg(feature = "mysql")]
        AnyDatabaseManager::MySql(_) => {
            let Ok(connection) = crate::connections::pending_connection(target.database) else {
                return true;
            };
            let found = Box::pin(crate::provisioning::marker(&connection)).await;
            connection.close().await;
            !matches!(
                found.map(|found| found.readiness),
                Ok(Readiness::Provisioning | Readiness::Unprovisioned)
            )
        }
        #[allow(
            unreachable_patterns,
            reason = "the MySQL arm, in a build with only that driver"
        )]
        _ => false,
    }
}

/// Drop `scratch`, the copy a restore loaded and couldn't put in place (PostgreSQL).
#[cfg_attr(
    not(feature = "postgres"),
    allow(
        clippy::unused_async,
        reason = "awaits only with the `postgres` feature"
    )
)]
async fn drop_copy(target: Target<'_>, scratch: &str) -> laravel::Result<()> {
    // Without the lock, which may be what was lost: the name is this restore's own, and another
    // command could only drop it too.
    #[cfg(feature = "postgres")]
    if target.manager.exists(scratch).await? {
        target.manager.drop(scratch).await?;
    }
    let _ = (target, scratch);
    Ok(())
}

/// After the drop: the lock is held, or held again when its session was lost with the drop's
/// reply; the tenant is still the one whose backup this is; and nothing has its database's name.
async fn still_ours(target: Target<'_>, lock: &mut DropLock) -> laravel::Result<()> {
    lock.keep_for(target.config, target.manager, target.wanted())
        .await?;
    if target.manager.exists(target.database).await? {
        return Err(failure(format!(
            "the connection was lost while the database `{}` was dropped, and another command \
             has made it again since",
            target.database
        )));
    }
    Ok(())
}

/// The scratch database's OID, which says whether it's still the one that was loaded.
#[allow(
    clippy::unused_async,
    reason = "awaits only with the `postgres` feature"
)]
async fn scratch_oid(manager: &AnyDatabaseManager, scratch: &str) -> laravel::Result<Option<i64>> {
    match manager {
        #[cfg(feature = "postgres")]
        AnyDatabaseManager::Postgres(postgres) => postgres.oid(scratch).await,
        #[allow(
            unreachable_patterns,
            reason = "the PostgreSQL arm, in a build with it"
        )]
        _ => {
            let _ = scratch;
            Ok(None)
        }
    }
}

/// The scratch database a restore that stopped after its drop was to put in place, and the
/// maintenance state it holds, which was the tenant's (PostgreSQL). Its names begin with `start`.
///
/// It's the oldest of those that are ready and the tenant's: another there was made by a restore
/// that stopped before it had given its own copy the state and dropped this one.
#[allow(
    clippy::unused_async,
    reason = "awaits only with the `postgres` feature"
)]
async fn kept_scratch(
    target: Target<'_>,
    start: &str,
) -> laravel::Result<Option<(String, Option<crate::maintenance::Maintenance>)>> {
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut, reason = "as above"))]
    let mut oldest = None;
    #[cfg(feature = "postgres")]
    for left in target.manager.prefixed_databases().await? {
        if !left.starts_with(start) {
            continue;
        }
        let Some(oid) = scratch_oid(target.manager, &left).await? else {
            continue;
        };
        let connection = crate::connections::pending_connection(&left)?;
        let found = async {
            let marker = Box::pin(crate::provisioning::marker(&connection)).await?;
            let state = crate::maintenance::read(&connection).await?;
            Ok::<_, laravel::Error>((marker, state))
        }
        .await;
        connection.close().await;
        // One that was still being loaded can't be read.
        let Ok((marker, state)) = found else {
            continue;
        };
        if is_ready_for(&marker, target.entry)
            && oldest.as_ref().is_none_or(|(oldest, _, _)| oid < *oldest)
        {
            oldest = Some((oid, left, state));
        }
    }
    let _ = (target, start);
    Ok(oldest.map(|(_, left, state): (i64, _, _)| (left, state)))
}

/// Give the scratch database `scratch` the tenant's maintenance `state` (PostgreSQL).
#[allow(
    clippy::unused_async,
    reason = "awaits only with the `postgres` feature"
)]
async fn put_state(
    scratch: &str,
    state: Option<&crate::maintenance::Maintenance>,
) -> laravel::Result<()> {
    #[cfg(feature = "postgres")]
    {
        let connection = crate::connections::pending_connection(scratch)?;
        let put = crate::maintenance::put(&connection, state).await;
        connection.close().await;
        put?;
    }
    let _ = (scratch, state);
    Ok(())
}

/// The tenant's database with a restore's [note](NOTE), if it's there and is one (MySQL). A server
/// that doesn't tell capitals apart may have a tenant's under its name.
#[cfg(feature = "mysql")]
async fn note(
    config: &TenancyConfig,
    key: &TenantKey,
    mysql: &crate::database::MySqlDatabaseManager,
) -> laravel::Result<Note> {
    let name = kept_name(config, key);
    if name.len() > crate::driver::max_database_name_len(Driver::MySql) {
        return Ok(Note::Impossible);
    }
    Ok(if !mysql.exists(&name).await? {
        Note::None(name)
    } else if mysql.holds_only(&name, NOTE).await? {
        Note::There(name)
    } else {
        Note::Impossible
    })
}

/// See [`note`].
#[cfg(feature = "mysql")]
enum Note {
    None(String),
    There(String),
    /// The name is too long, or another database has it.
    Impossible,
}

/// Note the tenant's maintenance `state` where the next restore finds it, should this one stop
/// before the tenant has a database again (MySQL).
#[allow(clippy::unused_async, reason = "awaits only with the `mysql` feature")]
async fn note_state(
    target: Target<'_>,
    state: Option<&crate::maintenance::Maintenance>,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    #[cfg(feature = "mysql")]
    #[allow(
        irrefutable_let_patterns,
        reason = "the only driver, in a MySQL-only build"
    )]
    if let AnyDatabaseManager::MySql(mysql) = target.manager {
        match note(target.config, target.entry.key(), mysql).await? {
            Note::None(name) | Note::There(name) => {
                let noted = lock.note(&name, state).await;
                if noted.is_err() && !lock.is_held().await {
                    // Nothing has been dropped, and noted again it says the same.
                    lock.keep_for(target.config, target.manager, target.wanted())
                        .await?;
                    lock.note(&name, state).await?;
                } else {
                    noted?;
                }
            }
            Note::Impossible => tracing::warn!(
                target: "laravel_rust_tenancy",
                tenant = %target.entry.key(),
                "the tenant's maintenance state couldn't be noted: should this restore stop before \
                 it's done, check the state after the next"
            ),
        }
    }
    let _ = (target, state, lock);
    Ok(())
}

/// The state [`note_state`] noted, when there's a note.
#[allow(clippy::unused_async, reason = "awaits only with the `mysql` feature")]
async fn noted_state(target: Target<'_>) -> laravel::Result<State> {
    #[cfg(feature = "mysql")]
    #[allow(
        irrefutable_let_patterns,
        reason = "the only driver, in a MySQL-only build"
    )]
    if let AnyDatabaseManager::MySql(mysql) = target.manager
        && let Note::There(name) = note(target.config, target.entry.key(), mysql).await?
        && mysql.has_table(&name, NOTE).await?
    {
        return crate::maintenance::noted(mysql.admin(), &format!("`{name}`.`{NOTE}`")).await;
    }
    let _ = target;
    Ok(None)
}

/// Drop what [`note_state`] made.
#[cfg(feature = "mysql")]
async fn drop_note(
    config: &TenancyConfig,
    key: &TenantKey,
    mysql: &crate::database::MySqlDatabaseManager,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    match note(config, key, mysql).await? {
        Note::There(name) => lock.drop_note(&name).await,
        Note::None(_) | Note::Impossible => Ok(()),
    }
}

/// Whether `marker` is a ready database's of tenant `entry`.
fn is_ready_for(marker: &crate::provisioning::Marker, entry: &TenantEntry) -> bool {
    marker.readiness == crate::provisioning::Readiness::Ready
        && match entry.database_identity() {
            StoredIdentity::Stored(stored) => marker.identity.as_deref() == Some(stored.as_str()),
            StoredIdentity::NotStored => false,
            StoredIdentity::Untracked => true,
        }
}

/// Drop every scratch database whose name begins with `start` (PostgreSQL), but not `keep`: what
/// restores of the tenant that failed or were killed left. Under the lock, none is another restore's to use.
#[allow(
    clippy::unused_async,
    reason = "awaits only with the `postgres` feature"
)]
async fn drop_scratches(
    manager: &AnyDatabaseManager,
    start: &str,
    keep: Option<&str>,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    #[cfg(feature = "postgres")]
    for left in manager.prefixed_databases().await? {
        if left.starts_with(start) && keep != Some(left.as_str()) {
            lock.drop_scratch(manager, &left).await?;
        }
    }
    let _ = (manager, start, keep, lock);
    Ok(())
}

/// Drop every copy of tenant `key`'s data that a restore made and left, when the tenant is removed:
/// scratch databases on PostgreSQL, on MySQL its note of the maintenance state, and on SQLite the
/// files it was copying beside the tenant's when its process was killed. `lock` is the database's drop lock, so no restore is using one.
#[cfg_attr(
    not(feature = "postgres"),
    allow(
        clippy::unused_async,
        reason = "awaits only with the `postgres` feature"
    )
)]
pub(crate) async fn drop_copies(
    config: &TenancyConfig,
    key: &TenantKey,
    manager: &AnyDatabaseManager,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    match manager {
        #[cfg(feature = "postgres")]
        AnyDatabaseManager::Postgres(_) => {
            // A prefix too long for a scratch database's name never had one.
            let Ok((start, _)) = scratch_name(config, key) else {
                return Ok(());
            };
            drop_scratches(manager, &start, None, lock).await
        }
        #[cfg(feature = "sqlite")]
        AnyDatabaseManager::Sqlite(sqlite) => {
            let _ = lock;
            let target = sqlite.path(&crate::driver::database_name(config, key)?)?;
            drop_partial_copies(&target).map_err(|error| {
                failure(format!(
                    "couldn't remove what a restore left beside `{}`: {error}",
                    target.display()
                ))
            })
        }
        #[cfg(feature = "mysql")]
        AnyDatabaseManager::MySql(mysql) => drop_note(config, key, mysql, lock).await,
    }
}

/// How the file a SQLite restore copies to ends, before 16 letters and digits.
#[cfg(feature = "sqlite")]
const PARTIAL: &str = "restore-";

/// Remove the files [`sqlite_restore`] was copying to beside `target`, with their side files.
#[cfg(feature = "sqlite")]
fn drop_partial_copies(target: &Path) -> std::io::Result<()> {
    let (Some(directory), Some(stem)) = (target.parent(), target.file_stem()) else {
        return Ok(());
    };
    let start = format!("{}.{PARTIAL}", stem.to_string_lossy());
    let entries = match std::fs::read_dir(directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix(&start))
            .map(|rest| {
                rest.trim_end_matches("-wal")
                    .trim_end_matches("-shm")
                    .trim_end_matches("-journal")
            })
            .is_some_and(|random| {
                random.len() == 16 && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        if ours && entry.file_type()?.is_file() {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Load `file` into `scratch` for tenant `entry` (PostgreSQL), and check its marker before it can
/// replace anything: `ready`, with the tenant's stored identity. Returns its OID. On failure the
/// scratch database is dropped.
async fn load_scratch(
    manager: &AnyDatabaseManager,
    scratch: &str,
    file: &Path,
    login: Option<&Login>,
    entry: &TenantEntry,
) -> laravel::Result<i64> {
    let loaded = async {
        Box::pin(load(manager, scratch, file, login, &None)).await?;
        let connection = crate::connections::pending_connection(scratch)?;
        let marker = Box::pin(crate::provisioning::marker(&connection)).await;
        connection.close().await;
        let marker = marker?;
        let ready = marker.readiness == crate::provisioning::Readiness::Ready;
        if is_ready_for(&marker, entry) {
            let oid = scratch_oid(manager, scratch).await?;
            oid.ok_or_else(|| failure(format!("the scratch database `{scratch}` is gone")))
        } else {
            Err(failure(format!(
                "the loaded backup's marker ({}, identity {}) isn't a ready database with \
                 tenant `{}`'s identity",
                if ready { "ready" } else { "not ready" },
                marker.identity.as_deref().unwrap_or("none"),
                entry.key()
            )))
        }
    }
    .await;
    if loaded.is_err() {
        let _ = manager.drop(scratch).await;
    }
    loaded
}

/// Rename the scratch database a PostgreSQL restore loaded, whose OID is `oid`, to the tenant's.
#[allow(
    clippy::unused_async,
    reason = "awaits only with the `postgres` feature"
)]
async fn rename_restored(
    target: Target<'_>,
    scratch: &str,
    oid: i64,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    #[cfg(feature = "postgres")]
    return lock
        .rename_restored(
            target.config,
            target.manager,
            (scratch, oid),
            target.wanted(),
        )
        .await;
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (target, scratch, oid, lock);
        Err(failure(
            "only PostgreSQL restores through a scratch database",
        ))
    }
}

/// Load `file` where the tenant's database was: SQLite's file copied into place, or on MySQL a new
/// database under the tenant's name, which first gets a `provisioning` marker with `identity`.
/// The dump's own marker, at `marker` in the file, goes into a table beside it, which takes its
/// place once everything is loaded, with the maintenance state in `before` if that's known. So the database has a marker throughout: without one, nothing
/// would show whose it is, and every command would refuse it.
///
/// Every step on MySQL names the database, so each runs only while the lock is held.
async fn load_in_place(
    target: Target<'_>,
    file: &Path,
    (login, marker): (Option<&Login>, Option<u64>),
    (identity, before): (Option<&str>, &State),
    lock: &mut DropLock,
) -> laravel::Result<()> {
    #[cfg(feature = "mysql")]
    #[allow(
        irrefutable_let_patterns,
        reason = "the only driver, in a MySQL-only build"
    )]
    if let AnyDatabaseManager::MySql(mysql) = target.manager {
        let input = marker_apart(file, marker)?;
        lock.create_database(target.config, target.manager, target.wanted())
            .await?;
        if let Some(identity) = identity {
            lock.mark_restoring(identity).await?;
        }
        let login = login.expect("a login for a server driver");
        let first = lock.loading().await?;
        let invocation = login.mysql(&tools().mysql, target.database, first.as_deref())?;
        lock.during(Box::pin(invocation.run(Some(input)))).await?;
        if let Some(state) = before {
            lock.put_state(LOADED_MARKER, state.as_ref()).await?;
        }
        Box::pin(finish_marker(target, mysql, lock)).await?;
        // The database has the state now.
        if let Err(error) = drop_note(target.config, target.entry.key(), mysql, lock).await {
            tracing::warn!(
                target: "laravel_rust_tenancy",
                tenant = %target.entry.key(),
                "the restore left its note of the tenant's maintenance state, which goes with the \
                 next: {error}"
            );
        }
        return Ok(());
    }
    let _ = (identity, marker);
    lock.during(Box::pin(load(
        target.manager,
        target.database,
        file,
        login,
        before,
    )))
    .await
}

/// Everything is loaded: the backup's marker takes the place of the one the restore wrote, and the
/// tenant's database is ready.
#[cfg(feature = "mysql")]
async fn finish_marker(
    target: Target<'_>,
    mysql: &crate::database::MySqlDatabaseManager,
    lock: &mut DropLock,
) -> laravel::Result<()> {
    let database = target.database;
    let old = format!("{MARKER}_{}", laravel::str::random(16).to_lowercase());
    if let Err(error) = lock.swap_marker(LOADED_MARKER, &old).await {
        // The reply may have been lost. The old one's name is this restore's own, so it's there
        // only if the swap was made, in the database this restore loaded.
        lock.keep_for(target.config, target.manager, target.wanted())
            .await?;
        if !mysql.has_table(database, &old).await? {
            return Err(error);
        }
    }
    if let Err(error) = mysql.drop_own_table(database, &old).await {
        tracing::warn!(
            target: "laravel_rust_tenancy",
            tenant = %target.entry.key(),
            "the restore left an unused table, `{old}`, in the tenant's database: {error}"
        );
    }
    Ok(())
}

/// Load `file` into `database`: SQLite's file copied into place, with the maintenance `state` if
/// that's known, or on PostgreSQL a new database
/// (closed to every role, when tenants have their own) loaded by `pg_restore` as `login`.
async fn load(
    manager: &AnyDatabaseManager,
    database: &str,
    file: &Path,
    login: Option<&Login>,
    state: &State,
) -> laravel::Result<()> {
    match manager {
        #[cfg(feature = "sqlite")]
        AnyDatabaseManager::Sqlite(sqlite) => {
            let target = sqlite.path(database)?;
            sqlite_restore(file, &target, state).await
        }
        #[cfg_attr(
            not(any(feature = "postgres", feature = "mysql")),
            allow(
                unreachable_patterns,
                reason = "a server driver's arm, in a SQLite-only build"
            )
        )]
        _ => {
            let _ = state;
            manager.create(database).await?;
            if with_config(crate::postgres_roles::enabled)? {
                // Closed to every role until the backup's contents are checked and granted.
                Box::pin(crate::postgres_roles::close_database(database)).await?;
            }
            let login = login.expect("a login for a server driver");
            let invocation = login.pg_restore(&tools().pg_restore, database, file);
            invocation.run(None).await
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
                Box::pin(crate::tenant_users::before_restore(key)).await?,
            ))
        } else {
            Ok(Self::Nothing)
        }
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
                    Box::pin(crate::tenant_users::after_restore(key, database)).await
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
/// in rollback-journal mode) and with the maintenance `state`, if that's known.
#[cfg(feature = "sqlite")]
async fn sqlite_restore(file: &Path, target: &Path, state: &State) -> laravel::Result<()> {
    use std::io::Read as _;
    let mut header = [0u8; 16];
    std::fs::File::open(file)
        .and_then(|mut opened| opened.read_exact(&mut header))
        .map_err(|error| failure(format!("couldn't read `{}`: {error}", file.display())))?;
    if &header != b"SQLite format 3\0" {
        return Err(failure("the backup isn't a SQLite database"));
    }
    let partial = target.with_extension(format!("{PARTIAL}{}", laravel::str::random(16)));
    let cleanup = Cleanup(Some(partial.clone()));
    std::fs::copy(file, &partial)
        .and_then(|_| make_private(&partial))
        .map_err(|error| failure(format!("couldn't copy the backup: {error}")))?;
    {
        // Opening it in WAL mode writes the mode into the file.
        let connection = crate::session::sqlite_file(&partial, SqliteOpen::Wal)
            .map_err(|error| failure(format!("couldn't open the restored copy: {error}")))?;
        let opened = async {
            connection.query("SELECT 1").scalar::<i64>().await?;
            if let Some(state) = state {
                crate::maintenance::put(&connection, state.as_ref()).await?;
                // Into the file itself, which is all that's moved.
                connection
                    .query("PRAGMA wal_checkpoint(TRUNCATE)")
                    .select()
                    .await?;
            }
            Ok::<_, laravel::Error>(())
        }
        .await;
        connection.close().await;
        opened.map_err(|error| failure(format!("couldn't open the restored copy: {error}")))?;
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
    let connection = crate::session::sqlite_file(source, SqliteOpen::ReadOnly)
        .map_err(|error| failure(format!("couldn't open the tenant's database: {error}")))?;
    let target_text = target
        .to_str()
        .ok_or_else(|| failure("the backup directory's path isn't UTF-8"))?;
    let result = connection
        .query("VACUUM INTO ?")
        .bind(target_text.to_owned())
        .statement()
        .await;
    connection.close().await;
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
    /// The same server and TLS, logged in as `user` with `password`.
    fn as_account(&self, user: String, password: String) -> Self {
        Self {
            user,
            password: Some(password),
            ..self.clone()
        }
    }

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
    /// be the first argument. `first` is a statement for `mysql` to begin with, and to go no
    /// further when it fails.
    fn mysql_login(&self, invocation: &mut Invocation, first: Option<&str>) -> laravel::Result<()> {
        if let Some(password) = &self.password {
            invocation.option_file(password)?;
        } else {
            // No password: never read one from the user's own option files either.
            invocation.arg("--no-defaults");
        }
        if let Some(first) = first {
            // Not in the option file: `~/.my.cnf` is read after it, and an `init-command` there
            // would take this one's place.
            invocation.arg(format!("--init-command={first}"));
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

    /// Dump `database`, its routines included, without the table `except`; or, without one, for
    /// [`only`](Invocation::only) a table.
    fn mysqldump(
        &self,
        program: &Path,
        database: &str,
        output: &Path,
        except: Option<&str>,
    ) -> laravel::Result<Invocation> {
        let mut invocation = Invocation::new(program);
        self.mysql_login(&mut invocation, None)?;
        invocation.arg("--single-transaction");
        // No GTID statements: they'd make MySQL lock every table for the dump (`FLUSH TABLES
        // WITH READ LOCK`, which needs RELOAD), and a restore into a server with GTIDs fails on
        // them.
        invocation.arg("--set-gtid-purged=OFF");
        invocation.arg("--triggers");
        invocation.arg("--no-tablespaces");
        invocation.arg_os(file_argument("--result-file=", output));
        if let Some(table) = except {
            invocation.arg(format!("--ignore-table={database}.{table}"));
            // Not again in the marker's own dump: they'd come after its table, and a routine's
            // text may look like the statements a restore finds that by.
            invocation.arg("--routines");
        }
        // The database alone, without `--databases`, so the dump has no `CREATE DATABASE` or
        // `USE`: it restores into whichever database it's given.
        invocation.arg(database.to_owned());
        Ok(invocation)
    }

    #[cfg(any(feature = "mysql", test))]
    fn mysql(
        &self,
        program: &Path,
        database: &str,
        first: Option<&str>,
    ) -> laravel::Result<Invocation> {
        let mut invocation = Invocation::new(program);
        self.mysql_login(&mut invocation, first)?;
        // It would go on in a new session, without what the first statement took.
        invocation.arg("--skip-reconnect");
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

    /// Write `password` to an option file in a new directory only this user can read, and pass it
    /// as `--defaults-extra-file`, the first argument.
    fn option_file(&mut self, password: &str) -> laravel::Result<()> {
        use std::io::Write as _;
        // A random name, made new (never reused): two runs at once in one process each get
        // their own. The process id and a timestamp weren't enough, as the clock's resolution
        // let two runs in the same microsecond pick the same name (R8-14).
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        let mut attempts = 0;
        let directory = loop {
            let directory = std::env::temp_dir().join(format!(
                "laravel_rust_tenancy_{}_{}",
                std::process::id(),
                laravel::str::random(16)
            ));
            match builder.create(&directory) {
                Ok(()) => break directory,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempts < 3 => {
                    attempts += 1;
                }
                Err(error) => {
                    return Err(failure(format!(
                        "couldn't create a private directory: {error}"
                    )));
                }
            }
        };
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
    async fn run(self, input: Option<Script<'_>>) -> laravel::Result<()> {
        let name = self.name();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let ran = async {
            let mut child = command.spawn()?;
            let stdin = child.stdin.take();
            // Together: it may stop reading to write an error, or end before it has read it all.
            let sending = async {
                match (input, stdin) {
                    (Some(script), Some(stdin)) => script.feed(stdin).await,
                    _ => Ok(()),
                }
            };
            let (sent, output) =
                futures_util::future::join(sending, child.wait_with_output()).await;
            output.map(|output| (sent, output))
        };
        let (sent, output) = match ran.await {
            Ok((sent, output)) => (sent, Ok(output)),
            Err(error) => (Ok(()), Err(error)),
        };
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
            return sent.map_err(|error| {
                failure(format!("`{name}` wasn't given the whole backup: {error}"))
            });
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

impl Script<'_> {
    /// Write it all to `stdin`, then close it.
    async fn feed(self, mut stdin: tokio::process::ChildStdin) -> std::io::Result<()> {
        use std::io::Read as _;
        use tokio::io::AsyncWriteExt as _;
        let mut file = std::fs::File::open(self.file)?.take(self.marker);
        let mut chunk = vec![0u8; 256 * 1024];
        let mut left = self.marker;
        while left > 0 {
            let read = file.read(&mut chunk)?;
            if read == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            stdin.write_all(&chunk[..read]).await?;
            left -= read as u64;
        }
        stdin.write_all(&self.rest).await?;
        stdin.shutdown().await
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

    /// The marker's statements are rewritten for another table, and nothing else in the dump is:
    /// not the row, whatever it holds, and not what follows the table.
    #[test]
    fn a_dumps_marker_is_loaded_beside_the_restores_own() {
        let before =
            "INSERT INTO `notes` VALUES (1,'DROP TABLE IF EXISTS `tenant_provisioning`;\\n');\n";
        let marker = "DROP TABLE IF EXISTS `tenant_provisioning`;\n\
                      CREATE TABLE `tenant_provisioning` (\n  \
                      CONSTRAINT `tenant_provisioning_chk_1` CHECK ((`id` = 1))\n);\n\
                      LOCK TABLES `tenant_provisioning` WRITE;\n\
                      INSERT INTO `tenant_provisioning` VALUES (1,'ready','`tenant_provisioning`');\n\
                      UNLOCK TABLES;\n";
        // A routine may hold the very line the marker's table begins with.
        let after = "DELIMITER ;;\nCREATE PROCEDURE `p`()\nBEGIN\n\
                     DROP TABLE IF EXISTS `tenant_provisioning`;\nEND ;;\nDELIMITER ;\n-- end";
        let directory = std::env::temp_dir().join(format!("dump-{}", laravel::str::random(16)));
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("acme.sql");
        std::fs::write(&file, format!("{before}{marker}{after}")).unwrap();
        let dump = read_dump(&file).unwrap();
        let script = marker_apart(&file, dump.marker).map(|script| (script.marker, script.rest));
        let missing = marker_apart(&file, None).is_err();
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!(dump.marker, Some(before.len() as u64));
        let (at, rest) = script.unwrap();
        assert_eq!(at, before.len() as u64);
        assert_eq!(
            String::from_utf8(rest).unwrap(),
            format!(
                "DROP TABLE IF EXISTS `tenant_provisioning_loaded`;\n\
                 CREATE TABLE `tenant_provisioning_loaded` (\n  \
                 CONSTRAINT `tenant_provisioning_loaded_chk_1` CHECK ((`id` = 1))\n);\n\
                 LOCK TABLES `tenant_provisioning_loaded` WRITE;\n\
                 INSERT INTO `tenant_provisioning_loaded` VALUES (1,'ready','`tenant_provisioning`');\n\
                 UNLOCK TABLES;\n{after}"
            )
        );
        assert!(missing, "a dump without a marker was taken");
    }

    /// What `read_dump` finds in `dump`.
    fn dumped(dump: &str) -> Dump {
        let directory = std::env::temp_dir().join(format!("dump-{}", laravel::str::random(16)));
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("acme.sql");
        std::fs::write(&file, dump).unwrap();
        let read = read_dump(&file);
        std::fs::remove_dir_all(&directory).unwrap();
        read.unwrap()
    }

    /// A backup made before 0.5.0-beta.1 has its routines after the marker's table. Whatever a
    /// comment or a string in one of them holds, the marker is the table.
    #[test]
    fn a_routine_after_the_marker_is_never_taken_for_it() {
        let marker = "DROP TABLE IF EXISTS `tenant_provisioning`;\n";
        let table = format!("{marker}CREATE TABLE `tenant_provisioning` (`id` int);\n");
        let lines = format!("DELIMITER ;\n{marker}");
        for (case, mode, body) in [
            ("a comment", "", format!("/*\n{lines}*/ SELECT 1")),
            (
                "a comment with `;;`",
                "",
                format!("/* ;;\n{lines}*/ SELECT 1"),
            ),
            ("a string", "", format!("SELECT ';;\n{lines}'")),
            (
                "a quote in a string",
                "",
                format!("SELECT 'it''s ;;\n{lines}'"),
            ),
            (
                "an escaped quote",
                "",
                format!("SELECT 'it\\'s ;;\n{lines}'"),
            ),
            (
                "a backslash that escapes nothing",
                "NO_BACKSLASH_ESCAPES",
                format!("SELECT '\\', ';;\n{lines}'"),
            ),
            ("double quotes", "", format!("SELECT \"' ;;\n{lines}\"")),
            ("a name", "", format!("SELECT 1 AS `;;\n{lines}`")),
            (
                "a quote in a line comment",
                "",
                format!("-- it's\n/*\n{lines}*/ SELECT 1"),
            ),
            (
                "a quote after a hash",
                "",
                format!("# it's\n/*\n{lines}*/ SELECT 1"),
            ),
        ] {
            let routine = format!(
                "/*!50003 SET sql_mode              = '{mode}' */ ;\nDELIMITER ;;\n\
                 CREATE DEFINER=`a`@`%` PROCEDURE `p`()\nBEGIN\n{body};\nEND ;;\nDELIMITER ;\n"
            );
            let old = dumped(&format!("-- dump\n{table}{routine}-- end\n"));
            assert_eq!(old.marker, Some(8), "{case}, in an old backup");
            assert!(old.definers.contains("a@%"), "{case}");
            let new = format!("-- dump\n{routine}");
            let at = new.len() as u64;
            let new = dumped(&format!("{new}{table}"));
            assert_eq!(new.marker, Some(at), "{case}, in a new backup");
        }
    }

    /// R8-14. Option files made at the same instant, from threads of one process, each get a
    /// directory of their own: none fails on a name another took.
    #[test]
    fn option_files_made_at_once_never_share_a_directory() {
        const THREADS: usize = 16;
        for _ in 0..50 {
            let start = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
            let made: Vec<_> = (0..THREADS)
                .map(|_| {
                    let start = std::sync::Arc::clone(&start);
                    std::thread::spawn(move || {
                        let mut invocation = Invocation::new(Path::new("mysqldump"));
                        start.wait();
                        invocation
                            .option_file("secret")
                            .map(|()| invocation)
                            .map_err(|error| error.to_string())
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect();
            let mut directories = Vec::new();
            for invocation in &made {
                let invocation = invocation.as_ref().expect("an option file of its own");
                directories.push(invocation.option_dir.clone().unwrap());
            }
            directories.sort();
            directories.dedup();
            assert_eq!(directories.len(), THREADS);
        }
    }

    /// A backup `VACUUM INTO` wrote is in rollback-journal mode; restored, it's in WAL mode as
    /// a new tenant file is, before any tenant connection opens it.
    #[cfg(feature = "sqlite")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_restored_sqlite_file_is_in_wal_mode() {
        let dir =
            std::env::temp_dir().join(format!("tenancy_test_restore_wal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (source, backup, target) = (
            dir.join("source.sqlite"),
            dir.join("backup.sqlite"),
            dir.join("target.sqlite"),
        );
        let connection =
            crate::session::sqlite_file(&source, crate::session::SqliteOpen::CreateWal).unwrap();
        connection
            .query("CREATE TABLE notes (id INTEGER PRIMARY KEY)")
            .unprepared()
            .await
            .unwrap();
        connection.close().await;
        sqlite_backup(&source, &backup).await.unwrap();
        let versions = |path: &Path| std::fs::read(path).unwrap()[18..20].to_vec();
        assert_eq!(
            versions(&backup),
            [1, 1],
            "VACUUM INTO writes rollback-journal mode"
        );

        sqlite_restore(&backup, &target, &None).await.unwrap();
        assert_eq!(versions(&target), [2, 2], "restored in WAL mode");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("target") && name != "target.sqlite")
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The file has the tenant's maintenance state before it takes the tenant's place, so it has it
    /// too when the restore stops right after.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_restored_sqlite_file_has_the_tenants_maintenance_state() {
        let dir = std::env::temp_dir().join(format!("sqlite-state-{}", laravel::str::random(12)));
        std::fs::create_dir_all(&dir).unwrap();
        let (backup, target) = (dir.join("backup.sqlite"), dir.join("target.sqlite"));
        let down = |message: &str| crate::maintenance::Maintenance {
            since: Some("then".to_owned()),
            message: Some(message.to_owned()),
            retry_after: Some(7),
        };
        let open = |path: &Path| {
            crate::session::sqlite_file(path, crate::session::SqliteOpen::CreateWal).unwrap()
        };
        let connection = open(&backup);
        // As an old backup's, without the columns.
        for sql in [
            "CREATE TABLE tenant_provisioning (id INTEGER PRIMARY KEY, status TEXT)",
            "INSERT INTO tenant_provisioning VALUES (1, 'ready')",
        ] {
            connection.query(sql).unprepared().await.unwrap();
        }
        connection.close().await;
        for (state, expected) in [
            (None, None),
            (Some(Some(down("now"))), Some(down("now"))),
            (Some(None), None),
        ] {
            sqlite_restore(&backup, &target, &state).await.unwrap();
            assert!(!target.with_extension("sqlite-wal").exists());
            let connection = open(&target);
            let found = crate::maintenance::read(&connection).await.unwrap();
            connection.close().await;
            assert_eq!(found, expected, "from a backup that's up");
        }
        let connection = open(&backup);
        crate::maintenance::write(&connection, &down("before"))
            .await
            .unwrap();
        connection.close().await;
        for (state, expected) in [(None, Some(down("before"))), (Some(None), None)] {
            sqlite_restore(&backup, &target, &state).await.unwrap();
            let connection = open(&target);
            let found = crate::maintenance::read(&connection).await.unwrap();
            connection.close().await;
            assert_eq!(found, expected, "from a backup that's down");
        }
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
        // The statement `mysql` begins with isn't in a file: `~/.my.cnf` is read after this one,
        // and an `init-command` there would take its place. The command line has the last word.
        let load = login
            .mysql(Path::new("mysql"), "tenancy_acme", Some("SELECT 1"))
            .unwrap();
        let args = all_text(&load);
        assert!(args.starts_with("--defaults-extra-file="), "{args}");
        assert!(args.contains("--init-command=SELECT 1"), "{args}");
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
        let restore = login
            .mysql(Path::new("mysql"), "tenancy_acme", Some("SELECT 1"))
            .unwrap();
        assert!(all_text(&restore).starts_with("--no-defaults"));
        assert!(restore.option_dir.is_none());
    }

    #[test]
    fn a_url_without_a_user_is_refused() {
        assert!(Login::from_url("postgres://localhost/app", Driver::Postgres).is_err());
    }
}
