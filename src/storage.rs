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
//! [`TenancyConfig::storage_prefix`]: crate::TenancyConfig::storage_prefix
//! [`TenancyConfig::delete_storage_on_deprovision`]: crate::TenancyConfig::delete_storage_on_deprovision

use std::time::Duration;

use laravel::storage::{Contents, Disk, EntryStream, FileResponse, Metadata, ReadFile};
use laravel::stream::StreamExt as _;
use laravel::time::{Dates as _, ToSpan as _};

use crate::config::with_config;
use crate::{TenancyError, TenantKey, tenancy};

/// The current tenant's files on the disk `name`.
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, the scope check's errors, and the
/// framework's error for an unknown disk.
pub fn disk(name: &str) -> laravel::Result<TenantDisk> {
    let key = require_key()?;
    TenantDisk::new(laravel::storage::disk(name)?, key, false)
}

/// The current tenant's files on the default disk.
///
/// # Errors
///
/// As [`disk`].
pub fn default_disk() -> laravel::Result<TenantDisk> {
    let key = require_key()?;
    TenantDisk::new(laravel::storage::default_disk()?, key, false)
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

fn require_key() -> laravel::Result<TenantKey> {
    tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())
}

/// `{storage_prefix}/{key}/`.
fn prefix_of(key: &TenantKey) -> laravel::Result<String> {
    let base = with_config(|config| config.storage_prefix.clone())?;
    let base = base.trim_matches('/');
    if base.is_empty() {
        Ok(format!("{key}/"))
    } else {
        Ok(format!("{base}/{key}/"))
    }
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
    /// The framework's error for an unknown disk.
    pub fn for_tenant(tenant: &TenantKey, name: &str) -> laravel::Result<Self> {
        Self::new(laravel::storage::disk(name)?, tenant.clone(), true)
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

    /// Read `relative`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put); the framework's `NotFound` for a missing file.
    pub async fn get(&self, relative: &str) -> laravel::Result<laravel::storage::Bytes> {
        self.disk.get(&self.path(relative)?).await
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

    /// Delete `relative`.
    ///
    /// # Errors
    ///
    /// As [`put`](Self::put).
    pub async fn delete(&self, relative: &str) -> laravel::Result<()> {
        self.disk.delete(&self.path(relative)?).await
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

    /// The directory for a listing: the prefix itself for `""`.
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
        let disk = TenantDisk::for_tenant(key, name)?;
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
            TenantDisk::for_tenant(key, &name)?.delete_all().await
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
