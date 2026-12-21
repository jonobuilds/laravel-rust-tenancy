//! Tenant databases as SQLite files in one directory.
//!
//! A tenant database named `tenant_acme` is the file `tenant_acme.sqlite` in
//! [`TenancyConfig::sqlite_directory`]. Before any file operation the package proves the path is
//! a regular file inside that directory:
//!
//! - the directory is canonicalised, and must still canonicalise to the same path each time;
//! - the file name is built from a validated name (ASCII letters, digits, `_`, `-`) and a fixed
//!   suffix, so it is one plain path component with no separator or `.`;
//! - an existing file must not be a symlink, a directory or anything but a regular file, must not
//!   have other hard links, and must canonicalise to a path whose parent is the directory;
//! - a new file is created exclusively (`O_CREAT | O_EXCL`), which never follows a symlink;
//! - after connecting, `PRAGMA database_list` must report that same canonical path for `main`.
//!
//! Anything else is refused with [`TenancyError::OutsideDirectory`].

use std::future::Future;
use std::path::{Path, PathBuf};

use laravel::config::database::Source;
use laravel::config::database::{SqliteJournalMode, SqliteOptions, SqliteSynchronous};
use laravel::db::Connection;
use laravel::db::{DatabaseManager, Driver};

use super::{TenantDatabaseManager, check_database_name, check_prefix};
use crate::config::{check_database_prefix, with_config};
use crate::{TenancyConfig, TenancyError};

/// The extension of a tenant database file.
pub(crate) const EXTENSION: &str = "sqlite";

/// The files SQLite keeps beside a database, removed with it.
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// How long a pending database's rename waits for SQLite to release a file its claim just
/// closed, and how often it looks, in milliseconds.
const SIDECAR_WAIT_MS: u64 = 2_000;
const SIDECAR_POLL_MS: u64 = 20;

/// The suffix of the migrator's lock file, beside the database. See `migrations::lock`.
pub(crate) const LOCK_SUFFIX: &str = "-lock";

/// Creates and drops tenant databases as SQLite files in one directory.
///
/// ```no_run
/// use laravel_rust_tenancy::database::{SqliteDatabaseManager, TenantDatabaseManager};
///
/// # async fn example() -> laravel::Result<()> {
/// let manager = SqliteDatabaseManager::new("/var/lib/app/tenants")?
///     .restrict_to_prefix("tenant_")?;
///
/// manager.create("tenant_acme").await?; // creates /var/lib/app/tenants/tenant_acme.sqlite
/// assert!(manager.exists("tenant_acme").await?);
///
/// // Refused before any file operation: the name isn't a plain file name.
/// assert!(manager.drop("../central").await.is_err());
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct SqliteDatabaseManager {
    directory: PathBuf,
    prefix: Option<String>,
    /// The pending pool's prefix, allowed as a second prefix only on the manager the pool uses.
    pending_prefix: Option<String>,
}

impl SqliteDatabaseManager {
    /// A manager for the files in `directory`, with no prefix restriction.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::SqliteDirectory`] when `directory` isn't absolute, doesn't exist,
    /// isn't a directory, or its canonical path isn't valid UTF-8.
    pub fn new(directory: impl AsRef<Path>) -> laravel::Result<Self> {
        Ok(Self {
            directory: canonical_directory(directory.as_ref())?,
            prefix: None,
            pending_prefix: None,
        })
    }

    /// A manager for [`TenancyConfig::sqlite_directory`], restricted to
    /// [`TenancyConfig::database_prefix`].
    ///
    /// # Errors
    ///
    /// Returns an error when the package isn't configured, the directory isn't set or usable, or
    /// the prefix is empty or invalid.
    ///
    /// # Panics
    ///
    /// Panics outside a Laravel application context.
    pub fn from_config() -> laravel::Result<Self> {
        let (directory, prefix) = with_config(|config: &TenancyConfig| {
            (
                config.sqlite_directory.clone(),
                config.database_prefix.clone(),
            )
        })?;
        let directory = directory.ok_or_else(unset)?;
        Self::new(directory)?.restrict_to_prefix(prefix)
    }

    /// Refuse to create or drop any database whose name doesn't start with `prefix`.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabasePrefix`] when `prefix` is empty or isn't ASCII
    /// letters, digits and `_`.
    pub fn restrict_to_prefix(mut self, prefix: impl Into<String>) -> laravel::Result<Self> {
        let prefix = prefix.into();
        check_database_prefix(&prefix)?;
        if prefix.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix { prefix }.into_error());
        }
        self.prefix = Some(prefix);
        Ok(self)
    }

    /// The prefix the manager is restricted to, if any.
    #[must_use]
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// The canonical directory the manager works in.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The checked path of `database`'s file: `{directory}/{database}.sqlite`.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidDatabaseName`] for a name that isn't a plain file name, and
    /// [`TenancyError::OutsideDirectory`] when the file exists but isn't a regular file inside
    /// the directory, or the directory itself has moved.
    pub fn path(&self, database: &str) -> laravel::Result<PathBuf> {
        check_database_name(database, Driver::Sqlite)?;
        checked_file(&self.directory, &file_name(database, ""))
    }

    fn check(&self, action: &'static str, database: &str) -> laravel::Result<PathBuf> {
        check_database_name(database, Driver::Sqlite)?;
        let pending = self
            .pending_prefix
            .as_deref()
            .is_some_and(|pending| database.starts_with(pending));
        if !pending {
            check_prefix(action, database, self.prefix.as_deref())?;
        }
        self.path(database)
    }

    /// Also allow creating and dropping databases under `pending`, the pending pool's prefix:
    /// for the pool's own manager, never the one requests and commands use.
    pub(crate) fn allow_pending_prefix(mut self, pending: &str) -> laravel::Result<Self> {
        check_database_prefix(pending)?;
        if pending.is_empty() {
            return Err(TenancyError::InvalidDatabasePrefix {
                prefix: pending.to_owned(),
            }
            .into_error());
        }
        self.pending_prefix = Some(pending.to_owned());
        Ok(self)
    }

    /// Rename the pending database `from` to the tenant database `to`: refused while SQLite
    /// keeps a file beside `from` (an open connection's write-ahead log or journal), then a
    /// hard link to the new name, which fails if anything is there, so two claims can't both
    /// take it, then the old name removed. Fails with [`TenancyError::DatabaseExists`] when
    /// `to` exists. The file keeps its device and inode.
    pub(crate) async fn rename_pending(&self, from: &str, to: &str) -> laravel::Result<()> {
        super::check_pending_rename(
            from,
            to,
            self.prefix.as_deref(),
            self.pending_prefix.as_deref(),
            Driver::Sqlite,
        )?;
        let source = self.path(from)?;
        let target = self.path(to)?;
        if !exists(&source)? {
            return Err(laravel::Error::msg(format!(
                "the SQLite database `{}` doesn't exist",
                source.display()
            )));
        }
        // The claim's own connection has just closed, and SQLite releases the file (removing
        // its `-wal` and `-shm`) on its worker thread a moment after the pool says it's closed:
        // wait for that, briefly. A file still open after that is someone else's.
        for suffix in SIDECARS {
            let sidecar = checked_file(&self.directory, &file_name(from, suffix))?;
            let mut waited = 0;
            while exists(&sidecar)? {
                if waited >= SIDECAR_WAIT_MS {
                    return Err(laravel::Error::msg(format!(
                        "`{}` is still open (SQLite keeps `{}` beside it), so it isn't renamed",
                        source.display(),
                        sidecar.display()
                    )));
                }
                tokio::time::sleep(std::time::Duration::from_millis(SIDECAR_POLL_MS)).await;
                waited += SIDECAR_POLL_MS;
            }
        }
        if let Err(error) = std::fs::hard_link(&source, &target) {
            return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
                TenancyError::DatabaseExists {
                    database: to.to_owned(),
                }
                .into_error()
            } else {
                io_error(&target, &error)
            });
        }
        std::fs::remove_file(&source).map_err(|error| io_error(&source, &error))?;
        for suffix in [LOCK_SUFFIX.to_owned(), format!("{LOCK_SUFFIX}-journal")] {
            remove_if_present(&self.directory, &file_name(from, &suffix))?;
        }
        checked_file(&self.directory, &file_name(to, ""))?;
        Ok(())
    }

    /// Whether a claim stopped between the two steps of [`rename_pending`](Self::rename_pending)
    /// (the hard link to `to`, then the unlink of `from`): `from` and `to` are one regular file
    /// under exactly these two names. Every other path refuses such a file, as a file with
    /// another link; this is the one that recognises it.
    pub(crate) fn half_renamed(&self, from: &str, to: &str) -> laravel::Result<bool> {
        super::check_pending_rename(
            from,
            to,
            self.prefix.as_deref(),
            self.pending_prefix.as_deref(),
            Driver::Sqlite,
        )?;
        let source = plain_path(&self.directory, &file_name(from, ""))?;
        let target = plain_path(&self.directory, &file_name(to, ""))?;
        one_file_two_names(&source, &target).map_err(|error| io_error(&source, &error))
    }

    /// Finish a rename a claim stopped half-way ([`half_renamed`](Self::half_renamed)): `from`,
    /// the pending name, is removed, leaving the file under `to` alone. `false`, with nothing
    /// changed, when the two names aren't in that state. Refused while SQLite keeps a `-wal`,
    /// `-shm` or `-journal` file beside either name: the file is open.
    pub(crate) fn finish_rename(&self, from: &str, to: &str) -> laravel::Result<bool> {
        if !self.half_renamed(from, to)? {
            return Ok(false);
        }
        for name in [from, to] {
            for suffix in SIDECARS {
                let sidecar = plain_path(&self.directory, &file_name(name, suffix))?;
                if exists(&sidecar)? {
                    return Err(laravel::Error::msg(format!(
                        "`{}` is open (SQLite keeps `{}` beside it), so its rename isn't finished",
                        self.directory.join(file_name(to, "")).display(),
                        sidecar.display()
                    )));
                }
            }
        }
        let source = plain_path(&self.directory, &file_name(from, ""))?;
        std::fs::remove_file(&source).map_err(|error| io_error(&source, &error))?;
        for suffix in [LOCK_SUFFIX.to_owned(), format!("{LOCK_SUFFIX}-journal")] {
            remove_if_present(&self.directory, &file_name(from, &suffix))?;
        }
        // The tenant's name now passes every check.
        checked_file(&self.directory, &file_name(to, ""))?;
        Ok(true)
    }

    /// Every `{pending prefix}….sqlite` file, as database names, in name order. Empty when the
    /// manager has no pending prefix.
    pub(crate) fn pending_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(pending) = &self.pending_prefix else {
            return Ok(Vec::new());
        };
        self.databases_starting(pending)
    }
}

impl TenantDatabaseManager for SqliteDatabaseManager {
    async fn create(&self, database: &str) -> laravel::Result<()> {
        let path = self.check("create", database)?;
        // Create the file exclusively: this fails when anything is at the path, a symlink
        // included, so two concurrent creates can't both succeed, and nothing swapped in after
        // the check is followed. An empty file is a valid, empty SQLite database.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    laravel::Error::msg(format!(
                        "the SQLite database `{}` already exists",
                        path.display()
                    ))
                } else {
                    io_error(&path, &error)
                }
            })?;

        // Write-ahead logging from the start: the mode is kept in the file, so every connection
        // to it (the migrator's, a backup's, a tool's) uses it, and no tenant connection has to
        // switch a busy file over on its first open.
        let connection = crate::session::sqlite_file(&path, crate::session::SqliteOpen::Wal)?;
        let verified = verify_file(&connection, &path).await;
        connection.close().await;
        verified?;
        // Check the file again, as a later open would.
        checked_file(&self.directory, &file_name(database, ""))?;
        Ok(())
    }

    fn drop(&self, database: &str) -> impl Future<Output = laravel::Result<()>> + Send {
        std::future::ready(self.remove(database))
    }

    fn exists(&self, database: &str) -> impl Future<Output = laravel::Result<bool>> + Send {
        std::future::ready(self.path(database).and_then(|path| exists(&path)))
    }
}

impl SqliteDatabaseManager {
    /// The bytes `database` takes on disk: its file and its write-ahead log, or `None` when it
    /// doesn't exist. Links aren't followed.
    pub(crate) fn size(&self, database: &str) -> laravel::Result<Option<u64>> {
        let path = self.path(database)?;
        let Some(main) = file_len(&path)? else {
            return Ok(None);
        };
        let wal = file_len(&self.directory.join(file_name(database, "-wal")))?.unwrap_or(0);
        Ok(Some(main + wal))
    }

    /// Every `{prefix}….sqlite` file in the directory, as database names (without the
    /// extension), in name order. Empty when the manager has no prefix.
    pub(crate) fn prefixed_databases(&self) -> laravel::Result<Vec<String>> {
        let Some(prefix) = &self.prefix else {
            return Ok(Vec::new());
        };
        self.databases_starting(prefix)
    }

    /// Every `{prefix}….sqlite` file, as database names, in name order.
    fn databases_starting(&self, prefix: &str) -> laravel::Result<Vec<String>> {
        let suffix = format!(".{EXTENSION}");
        let entries = std::fs::read_dir(&self.directory)
            .map_err(|error| io_error(&self.directory, &error))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_error(&self.directory, &error))?;
            if let Some(name) = entry.file_name().to_str()
                && let Some(database) = name.strip_suffix(&suffix)
                && database.starts_with(prefix)
            {
                names.push(database.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    /// Remove `database`'s file and the files SQLite and the migrator keep beside it.
    fn remove(&self, database: &str) -> laravel::Result<()> {
        let path = self.check("drop", database)?;
        if !exists(&path)? {
            return Err(laravel::Error::msg(format!(
                "the SQLite database `{}` doesn't exist",
                path.display()
            )));
        }

        // Every file checked before any is removed, so a refused drop removes nothing. While
        // another connection has the database open, its write-ahead log holds what the file
        // doesn't yet (such as the `dropping` marker): removing the log and then refusing would
        // lose that, and the next attempt would find no marker.
        for suffix in SIDECARS {
            checked_file(&self.directory, &file_name(database, suffix))?;
        }
        // Sidecars first, so a crash never leaves a write-ahead log for a later database of the
        // same name to replay. Each one is checked again as it's removed.
        for suffix in SIDECARS {
            remove_if_present(&self.directory, &file_name(database, suffix))?;
        }
        std::fs::remove_file(&path).map_err(|error| io_error(&path, &error))?;
        for suffix in [LOCK_SUFFIX.to_owned(), format!("{LOCK_SUFFIX}-journal")] {
            remove_if_present(&self.directory, &file_name(database, &suffix))?;
        }
        Ok(())
    }
}

/// `{database}.sqlite{suffix}`.
pub(crate) fn file_name(database: &str, suffix: &str) -> String {
    format!("{database}.{EXTENSION}{suffix}")
}

fn unset() -> laravel::Error {
    TenancyError::SqliteDirectory {
        reason: "must be set when the template connection uses SQLite".to_owned(),
    }
    .into_error()
}

/// The first canonical form of each configured SQLite directory, for [`canonical_directory`].
static SEEN: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, PathBuf>>> =
    std::sync::Mutex::new(None);

/// The canonical form of `directory`, which must be an absolute path to an existing directory.
pub(crate) fn canonical_directory(directory: &Path) -> laravel::Result<PathBuf> {
    let refuse = |reason: String| TenancyError::SqliteDirectory { reason }.into_error();
    if !directory.is_absolute() {
        return Err(refuse(format!(
            "must be an absolute path, not `{}`",
            directory.display()
        )));
    }
    let canonical = std::fs::canonicalize(directory)
        .map_err(|error| refuse(format!("`{}` can't be used: {error}", directory.display())))?;
    if !canonical.is_dir() {
        return Err(refuse(format!(
            "`{}` isn't a directory",
            directory.display()
        )));
    }
    if canonical.to_str().is_none() {
        return Err(refuse(format!(
            "`{}` isn't valid UTF-8",
            directory.display()
        )));
    }
    // The first canonical form of each configured path is kept for the life of the process: a
    // symlink in the path repointed later (REVIEW-4 suspicion 7) would otherwise move every
    // tenant registered after it to another directory without a word.
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let first = seen
        .get_or_insert_with(Default::default)
        .entry(directory.to_path_buf())
        .or_insert_with(|| canonical.clone());
    if *first != canonical {
        return Err(refuse(format!(
            "`{}` resolved to `{}` and now resolves to `{}`; restart the process if the move is intended",
            directory.display(),
            first.display(),
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// The path of `file_name` in `directory` (already canonical), proven to be inside it.
///
/// A missing file is fine: `file_name` is one plain component, so `directory/file_name` is in
/// the directory. An existing file must be a regular file (not a symlink, even one that points
/// back inside), have no other hard links, and canonicalise to `directory/file_name`. The
/// directory must still canonicalise to itself, so a directory swapped for a symlink after boot
/// is refused.
pub(crate) fn checked_file(directory: &Path, file_name: &str) -> laravel::Result<PathBuf> {
    let candidate = plain_path(directory, file_name)?;
    let refuse = || {
        TenancyError::OutsideDirectory {
            path: candidate.display().to_string(),
            directory: directory.display().to_string(),
        }
        .into_error()
    };

    match std::fs::symlink_metadata(&candidate) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(candidate),
        Err(error) => Err(io_error(&candidate, &error)),
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(refuse());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if metadata.nlink() > 1 {
                    return Err(refuse());
                }
            }
            let canonical = match std::fs::canonicalize(&candidate) {
                Ok(canonical) => canonical,
                // Gone since it was looked at, such as a `-shm` file SQLite removed as the last
                // connection closed: as if it were missing, and its name is already inside the
                // directory.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
                Err(error) => return Err(io_error(&candidate, &error)),
            };
            if canonical != candidate {
                return Err(refuse());
            }
            Ok(canonical)
        }
    }
}

/// `directory/file_name`, where `file_name` is one plain component and `directory` still
/// canonicalises to itself; the file itself isn't looked at.
fn plain_path(directory: &Path, file_name: &str) -> laravel::Result<PathBuf> {
    let candidate = directory.join(file_name);
    let is_plain = !file_name.is_empty()
        && !file_name.contains(['/', '\\', '\0'])
        && file_name != "."
        && file_name != ".."
        && Path::new(file_name).file_name() == Some(file_name.as_ref());
    if !is_plain || std::fs::canonicalize(directory).ok().as_deref() != Some(directory) {
        return Err(TenancyError::OutsideDirectory {
            path: candidate.display().to_string(),
            directory: directory.display().to_string(),
        }
        .into_error());
    }
    Ok(candidate)
}

/// Whether `a` and `b` are one regular file with exactly two links, these two names. Never
/// follows a link.
#[cfg(unix)]
fn one_file_two_names(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let look = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let (Some(a), Some(b)) = (look(a)?, look(b)?) else {
        return Ok(false);
    };
    Ok(a.file_type().is_file()
        && b.file_type().is_file()
        && a.nlink() == 2
        && b.nlink() == 2
        && a.dev() == b.dev()
        && a.ino() == b.ino())
}

/// Elsewhere a rename is never left half-way by a hard link the package can recognise.
#[cfg(not(unix))]
fn one_file_two_names(_a: &Path, _b: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// What makes a file the same file however it's reached: its device and inode on Unix, its
/// canonical path elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    path: PathBuf,
}

/// The identity of the file at `path`, following symlinks; `None` when there's no file.
pub(crate) fn identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::metadata(path).ok()?;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileIdentity {
            path: std::fs::canonicalize(path).ok()?,
        })
    }
}

/// Whether the checked `path` exists.
/// The length of the regular file at `path`, or `None` when there's none.
fn file_len(path: &Path) -> laravel::Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, &error)),
    }
}

fn exists(path: &Path) -> laravel::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// Remove `file_name` from `directory` if it's there, after checking it.
fn remove_if_present(directory: &Path, file_name: &str) -> laravel::Result<()> {
    let path = checked_file(directory, file_name)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&path, &error)),
    }
}

fn io_error(path: &Path, error: &std::io::Error) -> laravel::Error {
    laravel::Error::msg(format!("`{}`: {error}", path.display()))
}

/// The file `PRAGMA database_list` reports for `main`.
pub(crate) const MAIN_FILE_SQL: &str = "SELECT file FROM pragma_database_list WHERE name = 'main'";

/// A statement that fails unless the connection's main database is the file at `expected` (a
/// canonical path), for a pool to run on every new connection. `json()` of text that is never
/// JSON raises the error; `CASE` evaluates it only on a mismatch.
pub(crate) fn verify_file_sql(expected: &str) -> String {
    format!(
        "SELECT CASE WHEN file = '{}' THEN 1 ELSE json('not the tenant file: ' || file) END \
         FROM pragma_database_list WHERE name = 'main'",
        expected.replace('\'', "''")
    )
}

/// Fail unless `connection`'s main database is the file at `expected`.
async fn verify_file(connection: &Connection, expected: &Path) -> laravel::Result<()> {
    let actual: Option<String> = connection.query(MAIN_FILE_SQL).scalar::<String>().await?;
    if actual.as_deref().map(Path::new) == Some(expected) {
        Ok(())
    } else {
        Err(TenancyError::DatabaseMismatch {
            expected: expected.display().to_string(),
            actual,
        }
        .into_error())
    }
}

/// The connection options for an existing tenant file at `path`: never created on open, so a
/// pool reopened after the file is deleted fails rather than make a new empty database. Tenants
/// use write-ahead logging, so readers don't wait for a writer. `synchronous` and `busy_timeout`
/// come from the template URL when it sets them.
pub(crate) fn tenant_source(path: &Path, pragmas: TemplatePragmas) -> Source {
    let mut options = SqliteOptions::new().filename(path);
    options.in_memory = false;
    options.create_if_missing = false;
    options.journal_mode = Some(SqliteJournalMode::Wal);
    if let Some(synchronous) = pragmas.synchronous {
        options.synchronous = Some(synchronous);
    }
    if let Some(busy_timeout) = pragmas.busy_timeout {
        options.busy_timeout = busy_timeout.into();
    }
    Source::Sqlite(options)
}

/// The pragmas a template URL sets that tenant connections take too.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplatePragmas {
    /// `synchronous`, when the template sets it.
    pub(crate) synchronous: Option<SqliteSynchronous>,
    /// `busy_timeout`, when the template sets it.
    pub(crate) busy_timeout: Option<std::time::Duration>,
}

/// The boot check for an SQLite template: a URL to a file (never in memory, read-only,
/// immutable or through a custom VFS), and a usable `sqlite_directory`.
pub(crate) fn check_template(
    manager: &DatabaseManager,
    config: &TenancyConfig,
) -> laravel::Result<()> {
    let template = manager.configuration(&config.template_connection)?;
    check_template_source(&template.source).map_err(|reason| {
        TenancyError::UnsupportedTemplate {
            connection: config.template_connection.clone(),
            reason: reason.to_owned(),
        }
        .into_error()
    })?;
    let directory = config.sqlite_directory.as_deref().ok_or_else(unset)?;
    canonical_directory(directory)?;
    Ok(())
}

/// Why an SQLite template source can't be used for tenants, if it can't.
///
/// When it can, returns the pragmas tenant connections take from it.
///
/// `laravel-rust` 0.3 parses SQLite URLs itself. It reads `mode` (`ro`, `rw`, `rwc`, `memory`),
/// `cache` (`private`, `shared`), `journal_mode`, `synchronous`, `busy_timeout`, `foreign_keys`
/// and `statement_cache_capacity`, and ignores any other parameter. Only `mode`, `cache`,
/// `journal_mode`, `synchronous` and `busy_timeout` are accepted here, with the values the
/// framework accepts, spelled in lowercase, and one narrowing: tenant files are made, opened and
/// restored in WAL mode, so `journal_mode` may only be `wal`; another mode would disagree with
/// every tenant file and is refused. `synchronous` is one of `off`, `normal`, `full`, `extra`;
/// `busy_timeout` a whole number of milliseconds. Both apply to tenant connections. `immutable`
/// and `vfs`, which `SQLx` read and 0.3 ignores, are still refused, so a template written for
/// them fails at boot rather than quietly opening differently. Anything else, a parameter or a
/// value, is refused as unrecognised.
pub(crate) fn check_template_source(source: &Source) -> Result<TemplatePragmas, &'static str> {
    let Source::Url(url) = source else {
        return Err(
            "an SQLite template must be a URL, so the package can check it isn't in memory",
        );
    };
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .ok_or("an SQLite template must be an `sqlite:` URL")?;
    let (file, params) = rest.split_once('?').unwrap_or((rest, ""));
    if file.is_empty() || file == ":memory:" {
        return Err("in-memory SQLite databases can't hold tenants");
    }
    let mut pragmas = TemplatePragmas::default();
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match (&*key, &*value) {
            ("mode", "memory") => return Err("in-memory SQLite databases can't hold tenants"),
            ("mode", "ro") => return Err("a read-only SQLite template can't hold tenants"),
            ("mode", "rw" | "rwc")
            | ("cache", "private" | "shared")
            | ("immutable", "false" | "0")
            | ("journal_mode", "wal") => {}
            ("journal_mode", "delete" | "truncate" | "persist" | "memory" | "off") => {
                return Err(
                    "tenant SQLite files are made and opened in WAL mode, so a template \
                     `journal_mode` other than `wal` would disagree with every one of them",
                );
            }
            ("synchronous", level @ ("off" | "normal" | "full" | "extra")) => {
                pragmas.synchronous = Some(match level {
                    "off" => SqliteSynchronous::Off,
                    "normal" => SqliteSynchronous::Normal,
                    "full" => SqliteSynchronous::Full,
                    _ => SqliteSynchronous::Extra,
                });
            }
            ("busy_timeout", millis) if is_millis(millis) => {
                let millis = millis.parse().map_err(
                    |_| "its URL gives an SQLite pragma a value the package doesn't recognise",
                )?;
                pragmas.busy_timeout = Some(std::time::Duration::from_millis(millis));
            }
            ("journal_mode" | "synchronous" | "busy_timeout", _) => {
                return Err("its URL gives an SQLite pragma a value the package doesn't recognise");
            }
            ("immutable", _) => return Err("an immutable SQLite template can't hold tenants"),
            ("vfs", _) => return Err("a custom SQLite VFS can't be checked for tenants"),
            _ => return Err("its URL has a parameter the package doesn't recognise"),
        }
    }
    Ok(pragmas)
}

/// Whether `value` is a `busy_timeout` the framework reads: 1 to 20 ASCII digits that fit in a
/// `u64` of milliseconds.
fn is_millis(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_and_odd_templates_are_refused() {
        let url = |url: &str| check_template_source(&Source::Url(url.into()));
        assert!(url("sqlite:///tmp/central.sqlite").is_ok());
        assert!(url("sqlite://central.sqlite?mode=rwc&cache=private").is_ok());
        // The pragmas `laravel-rust` applies, with every value the package accepts.
        for accepted in [
            "sqlite://a.sqlite?journal_mode=wal",
            "sqlite://a.sqlite?journal_mode=wal&synchronous=normal",
            "sqlite://a.sqlite?synchronous=off&synchronous=full&synchronous=extra",
            "sqlite://a.sqlite?busy_timeout=5000",
            "sqlite://a.sqlite?busy_timeout=0",
            "sqlite://a.sqlite?mode=rwc&journal_mode=wal&synchronous=normal&busy_timeout=250",
        ] {
            assert!(url(accepted).is_ok(), "{accepted} refused");
        }
        // What tenant connections take: the last value given, as the framework applies them.
        assert_eq!(
            url("sqlite://a.sqlite?synchronous=full&busy_timeout=9&synchronous=normal"),
            Ok(TemplatePragmas {
                synchronous: Some(SqliteSynchronous::Normal),
                busy_timeout: Some(std::time::Duration::from_millis(9)),
            })
        );
        assert_eq!(url("sqlite://a.sqlite"), Ok(TemplatePragmas::default()));
        // Any journal mode but WAL disagrees with the tenant files.
        for other in ["delete", "truncate", "persist", "memory", "off"] {
            let refused = format!("sqlite://a.sqlite?journal_mode={other}");
            assert!(
                url(&refused).is_err_and(|reason| reason.contains("WAL mode")),
                "{refused}"
            );
        }
        for refused in [
            "sqlite://a.sqlite?journal_mode=WAL",
            "sqlite://a.sqlite?journal_mode=wal2",
            "sqlite://a.sqlite?journal_mode=",
            "sqlite://a.sqlite?journal_mode=wal&journal_mode=delete",
            "sqlite://a.sqlite?synchronous=2",
            "sqlite://a.sqlite?synchronous=Normal",
            "sqlite://a.sqlite?busy_timeout=-1",
            "sqlite://a.sqlite?busy_timeout=1.5",
            "sqlite://a.sqlite?busy_timeout=",
            "sqlite://a.sqlite?busy_timeout=99999999999999999999",
            "sqlite://a.sqlite?busy_timeout=%2B5",
            "sqlite://a.sqlite?locking_mode=exclusive",
            "sqlite://a.sqlite?journal_mode=wal&vfs=memdb",
            "sqlite::memory:",
            "sqlite://:memory:",
            "sqlite://?mode=memory",
            "sqlite://a.sqlite?mode=memory",
            "sqlite://a.sqlite?mode=ro",
            "sqlite://a.sqlite?immutable=true",
            "sqlite://a.sqlite?vfs=memdb",
            "sqlite://a.sqlite?unknown=1",
            "sqlite:",
            "postgres://localhost/a",
        ] {
            assert!(url(refused).is_err(), "{refused} passed");
        }
    }

    /// R4-12: the statement each new pool connection runs fails unless it opened the tenant's
    /// own file.
    #[test]
    fn the_per_connection_check_fails_on_another_file() {
        let directory = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("tenancy_verify_{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let (mine, other) = (
            directory.join("mine.sqlite"),
            directory.join("other.sqlite"),
        );
        let run = |path: PathBuf, expected: PathBuf| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let connection =
                        crate::session::sqlite_file(&path, crate::session::SqliteOpen::CreateWal)
                            .unwrap();
                    let sql = verify_file_sql(expected.to_str().unwrap());
                    let result = connection
                        .query(laravel::db::AssertSqlSafe(sql))
                        .select()
                        .await
                        .map(drop);
                    connection.close().await;
                    result
                })
        };
        assert!(run(mine.clone(), mine.clone()).is_ok());
        assert!(run(other, mine.clone()).is_err());
        // A quote in the path is escaped, not SQL.
        assert!(run(mine.clone(), directory.join("it's.sqlite")).is_err());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn file_names_must_be_one_plain_component() {
        let directory = std::env::temp_dir();
        let directory = std::fs::canonicalize(directory).unwrap();
        for name in ["", ".", "..", "../x", "a/b", "/abs", "a\\b", "a\0b"] {
            assert!(checked_file(&directory, name).is_err(), "{name:?} passed");
        }
        assert!(canonical_directory(Path::new("relative/dir")).is_err());
    }
}
