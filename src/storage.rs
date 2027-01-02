//! Tenant files: each tenant's files on a disk live under their own prefix.
//!
//! [`TenantDisk`] wraps a disk of the framework's [file storage](laravel::storage) and puts every
//! path under `{storage_prefix}/{tenant key}/` ([`TenancyConfig::storage_prefix`], `tenants` by
//! default), built from the tenant's validated key. A path that would leave the tenant's prefix
//! (`..`, an absolute path, a backslash, an empty or `.` segment, a control character) is refused
//! with [`TenancyError::OutsideTenantStorage`] before it reaches the disk. Every operation checks
//! the tenant scope again, so a disk made for one tenant fails closed if it's used inside
//! another's.
//!
//! ```no_run
//! use laravel_rust_tenancy::storage;
//!
//! # async fn example() -> laravel::Result<()> {
//! // Inside a tenant scope, such as a tenant route's handler:
//! let disk = storage::disk("public")?;
//! disk.put("avatars/1.png", vec![0u8; 4]).await?;
//! let url = disk.url("avatars/1.png").await?; // …/storage/tenants/acme/avatars/1.png
//! assert_eq!(storage::path("avatars/1.png")?, "tenants/acme/avatars/1.png");
//! # Ok(()) }
//! ```
//!
//! Outside a tenant scope, [`disk`] and [`path`] fail with [`TenancyError::NoTenant`]. Central
//! code that manages a tenant's files names the tenant with [`TenantDisk::for_tenant`].
//!
//! A tenant can have a disk of its own, such as a bucket in its own account: see [`TenantDisks`].
//!
//! [`TenancyConfig::storage_prefix`]: crate::TenancyConfig::storage_prefix
//! [`TenancyConfig::delete_storage_on_deprovision`]: crate::TenancyConfig::delete_storage_on_deprovision

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use laravel::config::filesystems::DiskConfig;
use laravel::http::UploadedFile;
use laravel::routing::Params;
use laravel::storage::{Bytes, Contents, Disk, EntryStream, FileResponse, Metadata, ReadFile};
use laravel::stream::{Stream, StreamExt as _};
use laravel::time::{Dates as _, ToSpan as _};

use crate::config::with_config;
use crate::lookup::Lookup;
use crate::{TenancyError, TenantKey, tenancy};

/// Disks that a tenant can have of its own, in
/// [`TenancyConfig::tenant_disks`](crate::TenancyConfig::tenant_disks): a bucket in the tenant's own
/// account, or in its own region.
///
/// Each has a name and a function that finds the tenant's disk by its key, or `None` for a tenant
/// that uses the application's disk of that name. The function runs centrally, so it can read the
/// tenant's row. [`open`] calls it each time, so a changed credential is used at once:
///
/// ```no_run
/// use laravel::Application;
/// use laravel::config::filesystems::{DiskConfig, S3Disk};
/// use laravel_rust_tenancy::{TenancyConfig, TenantKey, storage};
///
/// # struct Bucket { name: String, region: String, key: String, secret: String }
/// # async fn bucket_of(_: &TenantKey) -> laravel::Result<Option<Bucket>> { Ok(None) }
/// async fn uploads(key: TenantKey) -> laravel::Result<Option<DiskConfig>> {
///     // From the tenant's row, with the secret decrypted:
///     Ok(bucket_of(&key).await?.map(|bucket| {
///         S3Disk::new(bucket.name, bucket.region)
///             .credentials(bucket.key, bucket.secret)
///             .into()
///     }))
/// }
///
/// let app = Application::configure()
///     .with_config(|config, _env| {
///         config.section_mut::<TenancyConfig>().tenant_disks.add("uploads", uploads);
///     })
///     .create();
///
/// # async fn example() -> laravel::Result<()> {
/// // Inside a tenant scope:
/// storage::open("uploads").await?.put("logo.png", vec![0u8; 4]).await?;
/// # Ok(()) }
/// ```
///
/// A tenant's own disk can be any that the framework has a driver for. Paths keep the tenant's
/// prefix on it, so two tenants that name the same bucket still don't meet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantDisks(BTreeMap<String, Lookup<DiskConfig>>);

impl TenantDisks {
    /// Find tenants' own disk `name` with `find`, in place of an earlier function for that name.
    pub fn add<F, Fut>(&mut self, name: impl Into<String>, find: F) -> &mut Self
    where
        F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Option<DiskConfig>>> + Send + 'static,
    {
        self.0.insert(name.into(), Lookup::new(find));
        self
    }
}

/// The current tenant's files on its own disk `name`, or on the application's when the tenant has
/// none or [`TenancyConfig::tenant_disks`](crate::TenancyConfig::tenant_disks) doesn't name the disk.
///
/// # Errors
///
/// As [`disk`], the error of the function that finds the tenant's disk, and the framework's for a
/// disk it can't build. An error never falls back to the application's disk.
pub async fn open(name: &str) -> laravel::Result<TenantDisk> {
    let key = require_key()?;
    TenantDisk::new(resolve(&key, name).await?, key, false)
}

/// The disk `name` that `key` uses: its own, or the application's.
async fn resolve(key: &TenantKey, name: &str) -> laravel::Result<Disk> {
    let lookup = with_config(|config| config.tenant_disks.0.get(name).cloned())?;
    if let Some(lookup) = lookup
        && let Some(own) = lookup.find(key).await?
    {
        return laravel::storage::build(own);
    }
    laravel::storage::disk(name)
}

/// The application's disk `name`, unless tenants can have their own: that takes a lookup.
fn shared(name: &str) -> laravel::Result<Disk> {
    if with_config(|config| config.tenant_disks.0.contains_key(name))? {
        return Err(TenancyError::TenantDiskNeedsLookup {
            disk: name.to_owned(),
        }
        .into_error());
    }
    laravel::storage::disk(name)
}

/// The current tenant's files on the disk `name`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, the scope check's errors, the
/// framework's error for an unknown disk, and [`TenancyError::TenantDiskNeedsLookup`] for a disk
/// that tenants can have their own of: use [`open`].
pub fn disk(name: &str) -> laravel::Result<TenantDisk> {
    let key = require_key()?;
    TenantDisk::new(shared(name)?, key, false)
}

/// The current tenant's files on the default disk.
///
/// # Errors
///
/// As [`disk`].
pub fn default_disk() -> laravel::Result<TenantDisk> {
    let key = require_key()?;
    TenantDisk::new(shared(&laravel::config().filesystems.default)?, key, false)
}

/// `relative`, under the current tenant's prefix, as a path on any disk:
/// `{storage_prefix}/{key}/{relative}`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, and
/// [`TenancyError::OutsideTenantStorage`] for a path that would leave the prefix.
pub fn path(relative: &str) -> laravel::Result<String> {
    let key = require_key()?;
    Ok(format!("{}{}", prefix_of(&key)?, checked(relative)?))
}

/// Where [`routes`] serves the current tenant's files.
pub const FILES_PATH: &str = "/tenant-files";

/// Serve the current tenant's files on the disk `name` at [`FILES_PATH`]: `/tenant-files/logo.png`
/// on `acme`'s host is `acme`'s `logo.png`, and never another tenant's. Mount it **inside** the
/// group that identifies the tenant, such as the one with `InitializeTenancy`:
///
/// ```no_run
/// use laravel::routing::Router;
/// use laravel_rust_tenancy::storage;
///
/// # fn routes(route: &mut Router) {
/// // Inside the tenant group, after InitializeTenancy:
/// storage::routes(route, "public");
/// # }
/// ```
///
/// Anyone who can open the tenant's host can read every file of the tenant's on that disk, so add
/// your own middleware for files that need a login. A file that isn't there, and a path that would
/// leave the tenant's directory, answer `404`. [`file_url`] builds the links.
pub fn routes(route: &mut laravel::routing::Router, name: &str) {
    let name: std::sync::Arc<str> = name.into();
    route.get(
        &format!("{FILES_PATH}/{{*path}}"),
        // By name: a `{tenant}` in the group's own path or domain is a parameter too.
        move |Params(FilePath { path }): Params<FilePath>| {
            let name = name.clone();
            async move {
                let disk = open(&name).await?;
                if checked(&path).is_err() {
                    return Err(laravel::abort(404));
                }
                disk.response(&path)
            }
        },
    );
}

/// The path of a file in [`routes`]' route.
#[derive(serde::Deserialize)]
struct FilePath {
    path: String,
}

/// The URL of the current tenant's file `relative`, on the tenant's own host, as [`routes`] serves
/// it. It doesn't check that the file exists. For routes with no prefix before [`FILES_PATH`].
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, [`TenancyError::OutsideTenantStorage`] for a
/// path that would leave the tenant's directory, and as [`urls::origin`](crate::urls::origin).
pub fn file_url(relative: &str) -> laravel::Result<String> {
    use std::fmt::Write as _;
    let mut path = format!("{FILES_PATH}/");
    for byte in checked(relative)?.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            path.push(char::from(byte));
        } else {
            let _ = write!(path, "%{byte:02X}");
        }
    }
    crate::urls::current(&path)
}

fn require_key() -> laravel::Result<TenantKey> {
    tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())
}

/// `{storage_prefix}/{key}/`, written as the framework writes a path, without empty or `.`
/// segments: listings give the framework's paths, and the prefix is cut from them.
fn prefix_of(key: &TenantKey) -> laravel::Result<String> {
    let mut prefix = String::new();
    with_config(|config| {
        for segment in config.storage_prefix.split('/') {
            if !segment.is_empty() && segment != "." {
                prefix.push_str(segment);
                prefix.push('/');
            }
        }
    })?;
    Ok(format!("{prefix}{key}/"))
}

/// `relative` if it stays inside a tenant's prefix: not empty, relative, and made only of
/// segments that aren't empty, `.` or `..`, with no backslash, NUL or other control character.
fn checked(relative: &str) -> laravel::Result<&str> {
    let refused = || {
        TenancyError::OutsideTenantStorage {
            path: relative.chars().take(200).collect(),
        }
        .into_error()
    };
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.chars().any(|c| c == '\\' || c.is_control())
    {
        return Err(refused());
    }
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    if relative
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(refused());
    }
    Ok(relative)
}

/// One tenant's files on one disk: see [the module](self).
#[derive(Clone)]
pub struct TenantDisk {
    disk: Disk,
    key: TenantKey,
    prefix: String,
    /// Made by [`TenantDisk::for_tenant`]: usable centrally as well as in the tenant's scope.
    central: bool,
}

impl std::fmt::Debug for TenantDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantDisk")
            .field("tenant", &self.key)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl TenantDisk {
    fn new(disk: Disk, key: TenantKey, central: bool) -> laravel::Result<Self> {
        let prefix = prefix_of(&key)?;
        Ok(Self {
            disk,
            key,
            prefix,
            central,
        })
    }

    /// `tenant`'s files on the disk `name`, for central code: a console command, a job that
    /// runs centrally, deprovisioning. It works with no tenant in scope and in `tenant`'s own
    /// scope, and fails inside another tenant's.
    ///
    /// # Errors
    ///
    /// The framework's error for an unknown disk, and [`TenancyError::TenantDiskNeedsLookup`] for
    /// one that tenants can have their own of: use [`TenantDisk::open`].
    pub fn for_tenant(tenant: &TenantKey, name: &str) -> laravel::Result<Self> {
        Self::new(shared(name)?, tenant.clone(), true)
    }

    /// [`for_tenant`](Self::for_tenant), on `tenant`'s own disk `name` if it has one: what
    /// [`open`] is to [`disk`].
    ///
    /// # Errors
    ///
    /// As [`open`], but for the scope.
    pub async fn open(tenant: &TenantKey, name: &str) -> laravel::Result<Self> {
        Self::new(resolve(tenant, name).await?, tenant.clone(), true)
    }

    /// The tenant whose files these are.
    #[must_use]
    pub const fn tenant(&self) -> &TenantKey {
        &self.key
    }

    /// The prefix every path is put under, such as `tenants/acme/`.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The path on the underlying disk for `relative`, after checking the scope and the path.
    ///
    /// # Errors
    ///
    /// [`TenancyError::OutsideTenantStorage`] for a path that would leave the prefix, and
    /// [`TenancyError::TenantStorageMismatch`] when another tenant is in scope (or, for a disk
    /// from [`disk`], no tenant is).
    pub fn path(&self, relative: &str) -> laravel::Result<String> {
        self.check_scope()?;
        Ok(format!("{}{}", self.prefix, checked(relative)?))
    }

    /// The filesystem path of `relative` on a local disk, for a tool that needs a real file, such
    /// as an image library or a command-line program. `""` gives the tenant's directory. `None`
    /// for a disk that isn't local. The file doesn't have to exist.
    ///
    /// This is the framework's `Disk::path`. [`path`](Self::path) is the path on the disk instead.
    ///
    /// Nothing checks what's done with the result: a program given the path can follow a symbolic
    /// link out of the disk, which the disk's own methods never do.
    ///
    /// ```no_run
    /// # fn example() -> laravel::Result<()> {
    /// use laravel_rust_tenancy::storage;
    ///
    /// if let Some(path) = storage::disk("local")?.local_path("imports/orders.csv")? {
    ///     // …/storage/app/private/tenants/acme/imports/orders.csv
    /// #   let _ = path;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// The path and scope checks of [`path`](Self::path).
    pub fn local_path(&self, relative: &str) -> laravel::Result<Option<PathBuf>> {
        self.disk.path(&self.directory(relative)?)
    }

    /// The prefix itself, as a directory path, after checking the scope.
    fn root(&self) -> laravel::Result<String> {
        self.check_scope()?;
        Ok(self.prefix.trim_end_matches('/').to_owned())
    }

    fn check_scope(&self) -> laravel::Result<()> {
        match tenancy::current_tenant_key()? {
            Some(current) if current == self.key => Ok(()),
            None if self.central => Ok(()),
            current => Err(TenancyError::TenantStorageMismatch {
                disk: self.key.to_string(),
                current: current.map(|key| key.to_string()),
            }
            .into_error()),
        }
    }

    /// The underlying disk's path relative to the prefix, for listings.
    fn strip(prefix: &str, path: &str) -> String {
        path.strip_prefix(prefix).unwrap_or(path).to_owned()
    }

    /// Write `contents` to `relative`.
    ///
    /// # Errors
    ///
    /// The path and scope checks of [`path`](Self::path), and the disk's error.
    pub async fn put(&self, relative: &str, contents: impl Contents) -> laravel::Result<()> {
        self.disk.put(&self.path(relative)?, contents).await
    }

    /// Write a stream to `relative`, replacing any file there.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), and the stream's error.
    pub async fn write_stream<S, E>(&self, relative: &str, stream: S) -> laravel::Result<()>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + 'static,
        E: Into<laravel::Error> + 'static,
    {
        self.disk.write_stream(&self.path(relative)?, stream).await
    }

    /// Store an upload in the directory `directory` (`""` for the tenant's root) under a random
    /// name, and return its path relative to the tenant's prefix.
    ///
    /// Use this and [`put_file_as`](Self::put_file_as) rather than the upload's own `store` and
    /// `store_as`, which write to the disk outside every tenant's prefix.
    ///
    /// ```no_run
    /// # async fn example(avatar: laravel::http::UploadedFile) -> laravel::Result<()> {
    /// use laravel_rust_tenancy::storage;
    ///
    /// let path = storage::disk("public")?.put_file("avatars", &avatar).await?; // avatars/7kQ2….png
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), and an error if the upload can't be read.
    pub async fn put_file(&self, directory: &str, file: &UploadedFile) -> laravel::Result<String> {
        let stored = self
            .disk
            .put_file(&self.directory(directory)?, file)
            .await?;
        let name = stored.rsplit('/').next().unwrap_or(&stored);
        Self::join(directory, name)
    }

    /// Store an upload as `name` in the directory `directory` (`""` for the tenant's root), and
    /// return its path relative to the tenant's prefix.
    ///
    /// # Errors
    ///
    /// As [`put_file`](Self::put_file), for `name` too.
    pub async fn put_file_as(
        &self,
        directory: &str,
        file: &UploadedFile,
        name: &str,
    ) -> laravel::Result<String> {
        let to = self.directory(directory)?;
        let name = checked(name)?;
        self.disk.put_file_as(&to, file, name).await?;
        Self::join(directory, name)
    }

    /// `name` in the directory `directory`, relative to the prefix.
    fn join(directory: &str, name: &str) -> laravel::Result<String> {
        if directory.is_empty() {
            Ok(name.to_owned())
        } else {
            Ok(format!("{}/{name}", checked(directory)?))
        }
    }

    /// Read `relative`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put); the framework's `NotFound` for a missing file.
    pub async fn get(&self, relative: &str) -> laravel::Result<Bytes> {
        self.disk.get(&self.path(relative)?).await
    }

    /// Read `relative` if it has at most `limit` bytes.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get), and the framework's `TooLarge` for a file over `limit`.
    pub async fn get_with_limit(&self, relative: &str, limit: u64) -> laravel::Result<Bytes> {
        self.disk.get_with_limit(&self.path(relative)?, limit).await
    }

    /// Read the JSON file `relative` as a `T`.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get), and an error for a file that isn't JSON matching `T`.
    pub async fn json<T: serde::de::DeserializeOwned>(&self, relative: &str) -> laravel::Result<T> {
        self.disk.json(&self.path(relative)?).await
    }

    /// Stream `relative`.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn read_stream(&self, relative: &str) -> laravel::Result<ReadFile> {
        self.disk.read_stream(&self.path(relative)?).await
    }

    /// Whether `relative` exists.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn exists(&self, relative: &str) -> laravel::Result<bool> {
        self.disk.exists(&self.path(relative)?).await
    }

    /// Whether `relative` is missing.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn missing(&self, relative: &str) -> laravel::Result<bool> {
        self.disk.missing(&self.path(relative)?).await
    }

    /// The size of `relative` in bytes.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn size(&self, relative: &str) -> laravel::Result<u64> {
        self.disk.size(&self.path(relative)?).await
    }

    /// The metadata of `relative`.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn metadata(&self, relative: &str) -> laravel::Result<Metadata> {
        self.disk.metadata(&self.path(relative)?).await
    }

    /// The MIME type of `relative`, or `None` when the disk doesn't know it.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn mime_type(&self, relative: &str) -> laravel::Result<Option<String>> {
        self.disk.mime_type(&self.path(relative)?).await
    }

    /// When `relative` was last changed, or `None` when the disk doesn't say.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn last_modified(&self, relative: &str) -> laravel::Result<Option<SystemTime>> {
        self.disk.last_modified(&self.path(relative)?).await
    }

    /// Delete `relative`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn delete(&self, relative: &str) -> laravel::Result<()> {
        self.disk.delete(&self.path(relative)?).await
    }

    /// Delete several files, in as few requests as the disk allows. A file that isn't there is
    /// skipped. Every path is checked before any file is deleted.
    ///
    /// When some files can't be deleted, the others still are, and the error is the framework's
    /// [`DeleteFailed`](laravel::storage::DeleteFailed). Its paths are the disk's, with the
    /// tenant's [`prefix`](Self::prefix).
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put) for any of the paths, and `DeleteFailed`.
    pub async fn delete_many(
        &self,
        paths: impl IntoIterator<Item: AsRef<str>>,
    ) -> laravel::Result<()> {
        // Even with no paths, as every other method.
        self.check_scope()?;
        let paths = paths
            .into_iter()
            .map(|relative| self.path(relative.as_ref()))
            .collect::<laravel::Result<Vec<_>>>()?;
        self.disk.delete_many(paths).await
    }

    /// Copy `from` to `to`, both inside the tenant's prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), for either path.
    pub async fn copy(&self, from: &str, to: &str) -> laravel::Result<()> {
        self.disk.copy(&self.path(from)?, &self.path(to)?).await
    }

    /// Move `from` to `to`, both inside the tenant's prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), for either path.
    pub async fn move_to(&self, from: &str, to: &str) -> laravel::Result<()> {
        self.disk.move_to(&self.path(from)?, &self.path(to)?).await
    }

    /// Copy `relative` to the same path on another disk, inside the same tenant's prefix there.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel_rust_tenancy::storage;
    ///
    /// let local = storage::disk("local")?;
    /// local.copy_to_disk(&storage::disk("s3")?, "reports/monthly.csv").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`copy_to_disk_as`](Self::copy_to_disk_as).
    pub async fn copy_to_disk(&self, destination: &Self, relative: &str) -> laravel::Result<()> {
        self.copy_to_disk_as(destination, relative, relative).await
    }

    /// Copy `from` to `to` on another disk, inside the same tenant's prefix there.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), for either path and either disk, and
    /// [`TenancyError::TenantStorageMismatch`] when `destination` is another tenant's, central
    /// code included.
    pub async fn copy_to_disk_as(
        &self,
        destination: &Self,
        from: &str,
        to: &str,
    ) -> laravel::Result<()> {
        let (from, to) = self.between(destination, from, to)?;
        self.disk
            .copy_to_disk_as(&destination.disk, &from, &to)
            .await
    }

    /// Move `relative` to the same path on another disk, inside the same tenant's prefix there.
    ///
    /// # Errors
    ///
    /// As [`copy_to_disk_as`](Self::copy_to_disk_as).
    pub async fn move_to_disk(&self, destination: &Self, relative: &str) -> laravel::Result<()> {
        self.move_to_disk_as(destination, relative, relative).await
    }

    /// Move `from` to `to` on another disk, inside the same tenant's prefix there.
    ///
    /// # Errors
    ///
    /// As [`copy_to_disk_as`](Self::copy_to_disk_as).
    pub async fn move_to_disk_as(
        &self,
        destination: &Self,
        from: &str,
        to: &str,
    ) -> laravel::Result<()> {
        let (from, to) = self.between(destination, from, to)?;
        self.disk
            .move_to_disk_as(&destination.disk, &from, &to)
            .await
    }

    /// `from` on this disk and `to` on `destination`, after checking that both disks are the same
    /// tenant's. The scope can't tell that centrally, where every tenant's disk works.
    fn between(
        &self,
        destination: &Self,
        from: &str,
        to: &str,
    ) -> laravel::Result<(String, String)> {
        let paths = (self.path(from)?, destination.path(to)?);
        if self.key != destination.key {
            return Err(TenancyError::TenantStorageMismatch {
                disk: destination.key.to_string(),
                current: Some(self.key.to_string()),
            }
            .into_error());
        }
        Ok(paths)
    }

    /// The files directly in the directory `relative` (`""` for the tenant's root), as paths
    /// relative to the tenant's prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn files(&self, relative: &str) -> laravel::Result<EntryStream> {
        let directory = self.directory(relative)?;
        Ok(self.relative(self.disk.files(&directory)))
    }

    /// The files in the directory `relative` and its subdirectories, relative to the prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn all_files(&self, relative: &str) -> laravel::Result<EntryStream> {
        let directory = self.directory(relative)?;
        Ok(self.relative(self.disk.all_files(&directory)))
    }

    /// The directories directly in the directory `relative`, relative to the prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn directories(&self, relative: &str) -> laravel::Result<EntryStream> {
        let directory = self.directory(relative)?;
        Ok(self.relative(self.disk.directories(&directory)))
    }

    /// The directories in the directory `relative` and its subdirectories, relative to the prefix.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn all_directories(&self, relative: &str) -> laravel::Result<EntryStream> {
        let directory = self.directory(relative)?;
        Ok(self.relative(self.disk.all_directories(&directory)))
    }

    /// Create the directory `relative` and any missing parents.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn make_directory(&self, relative: &str) -> laravel::Result<()> {
        self.disk.make_directory(&self.path(relative)?).await
    }

    /// Whether the directory `relative` exists.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn directory_exists(&self, relative: &str) -> laravel::Result<bool> {
        self.disk.directory_exists(&self.path(relative)?).await
    }

    /// Delete the directory `relative` and everything in it.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn delete_directory(&self, relative: &str) -> laravel::Result<()> {
        self.disk.delete_directory(&self.path(relative)?).await
    }

    /// Delete every file the tenant has on this disk: its whole prefix.
    ///
    /// # Errors
    ///
    /// The scope check's errors and the disk's.
    pub async fn delete_all(&self) -> laravel::Result<()> {
        self.disk.delete_directory(&self.root()?).await
    }

    /// The public URL of `relative`, on a disk that serves its files (the `public` disk, a
    /// mounted public local disk, or a bucket's public URL).
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put), and the framework's error for a disk without URLs.
    pub async fn url(&self, relative: &str) -> laravel::Result<String> {
        self.disk.url(&self.path(relative)?).await
    }

    /// A signed URL to `relative` that works for `lifetime`, on a mounted local disk or a
    /// bucket.
    ///
    /// # Errors
    ///
    /// As [`url`](Self::url).
    pub async fn temporary_url(
        &self,
        relative: &str,
        lifetime: Duration,
    ) -> laravel::Result<String> {
        let seconds = i64::try_from(lifetime.as_secs()).unwrap_or(i64::MAX);
        let expires = laravel::now().plus(seconds.seconds());
        self.disk
            .temporary_url(&self.path(relative)?, expires)
            .await
    }

    /// A download response for `relative`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn download(&self, relative: &str) -> laravel::Result<FileResponse> {
        self.disk.download(&self.path(relative)?)
    }

    /// A response that shows `relative` in the browser rather than downloading it. The framework
    /// sends it with a policy that keeps an uploaded page or SVG from running scripts.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub fn response(&self, relative: &str) -> laravel::Result<FileResponse> {
        self.disk.response(&self.path(relative)?)
    }

    /// The directory for a listing or an upload: the prefix itself for `""`.
    fn directory(&self, relative: &str) -> laravel::Result<String> {
        if relative.is_empty() {
            self.root()
        } else {
            self.path(relative)
        }
    }

    fn relative(&self, entries: EntryStream) -> EntryStream {
        let prefix = self.prefix.clone();
        Box::pin(entries.map(move |entry| entry.map(|path| Self::strip(&prefix, &path))))
    }
}

/// `tenants:usage`: how many files `key` has on the disk `name`, and their bytes. Reads every
/// file's size, so it costs a request per file on a remote disk.
pub(crate) async fn usage(key: &TenantKey, name: &str) -> laravel::Result<(u64, u64)> {
    Box::pin(tenancy::central(async {
        let disk = TenantDisk::open(key, name).await?;
        let mut files = disk.all_files("")?;
        let (mut count, mut bytes) = (0_u64, 0_u64);
        while let Some(path) = files.next().await {
            let path = path?;
            bytes = bytes.saturating_add(disk.size(&path).await?);
            count += 1;
        }
        Ok((count, bytes))
    }))
    .await
}

/// Deprovisioning: delete `key`'s prefix on each disk in
/// [`TenancyConfig::delete_storage_on_deprovision`](crate::TenancyConfig::delete_storage_on_deprovision).
/// Returns the disks it cleared.
pub(crate) async fn delete_for_deprovision(key: &TenantKey) -> laravel::Result<Vec<String>> {
    let disks = with_config(|config| config.delete_storage_on_deprovision.clone())?;
    let mut cleared = Vec::with_capacity(disks.len());
    for name in disks {
        Box::pin(tenancy::central(async {
            TenantDisk::open(key, &name).await?.delete_all().await
        }))
        .await?;
        cleared.push(name);
    }
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use super::checked;

    #[test]
    fn paths_stay_inside_the_prefix() {
        for path in [
            "a.png",
            "avatars/1.png",
            "a/b/c.txt",
            "dir/",
            "..a",
            "a..",
            ".env",
        ] {
            assert!(checked(path).is_ok(), "{path}");
        }
        for path in [
            "",
            "/",
            "/etc/passwd",
            "..",
            "../b",
            "a/../../b",
            "a/./b",
            "./a",
            "a//b",
            "a\\b",
            "..\\b",
            "a/\u{0}b",
            "a\nb",
            "//",
            "a/..",
        ] {
            assert!(checked(path).is_err(), "{path:?}");
        }
    }
}
