# Storage {#tenant-storage}

## Introduction

Files go through the framework's [file storage](https://github.com/laravel/rust-framework/blob/0.x/docs/filesystem.md), on named disks, local or S3-compatible. The package keeps each tenant's files in a directory of their own on any disk, so `acme`'s avatars and `globex`'s avatars never meet:

```text
{storage_prefix}/{tenant key}/{your path}      e.g. tenants/acme/avatars/1.png
```

You ask for a disk by name inside a tenant, and pass paths relative to the tenant's directory. The package adds the prefix, and refuses any path that would leave it. It works the same in both modes and on every driver, since files aren't in the database.

## Using a tenant's disk {#using-a-tenant-s-disk}

Inside a tenant scope, such as a tenant route's handler or a `TenantAware` job, ask for a disk by name:

```rust no_run
use laravel_rust_tenancy::storage;

async fn upload_avatar(user_id: i64, png: Vec<u8>) -> laravel::Result<String> {
    let disk = storage::disk("public")?;
    let file = format!("avatars/{user_id}.png");
    disk.put(&file, png).await?;
    // The public URL of tenants/acme/avatars/1.png.
    disk.url(&file).await
}
```

`storage::disk` returns a `TenantDisk`. It has the disk's everyday methods, each taking a path **relative to the tenant's prefix**: `put`, `get`, `read_stream`, `exists`, `missing`, `size`, `metadata`, `delete`, `copy`, `move_to`, `files`, `all_files`, `directories`, `delete_directory`, `delete_all`, `download`, and the URL helpers below. Listings return paths relative to the prefix too.

- `storage::default_disk()` is the same for the default disk.
- `storage::path("avatars/1.png")` gives the full path (`tenants/acme/avatars/1.png`), for code that talks to a disk directly.

The prefix is `storage_prefix` (`tenants` by default; see [Configuration](/reference/configuration#tenancyconfig)) plus the tenant's validated key.

## Linking to files {#urls}

- `disk.url(path)` is the file's **public URL**, on a disk that serves its files: the `public` disk (served at `/storage`), a local disk mounted `.public()`, or a bucket with a public URL.
- `disk.temporary_url(path, lifetime)` is a **signed URL** that works for `lifetime`, on a mounted local disk or a bucket.

Both are the framework's URLs for the prefixed path. A public URL is public: anyone with it can fetch the file, from any host.

For private files, use a private disk and hand out temporary URLs, or serve them through a tenant route with `disk.download(path)`, which runs inside the tenant's scope.

## Reaching a tenant's files from central code {#central-code}

A console command, a central job or an admin panel names the tenant:

```rust no_run
use laravel_rust_tenancy::TenantKey;
use laravel_rust_tenancy::storage::TenantDisk;

async fn exports_size(key: &TenantKey) -> laravel::Result<u64> {
    let disk = TenantDisk::for_tenant(key, "local")?;
    disk.size("exports/latest.csv").await
}
```

`TenantDisk::for_tenant` works with no tenant in scope, and in that tenant's own scope. Inside another tenant's scope it fails with `TenantStorageMismatch`.

## Deleting a tenant's files on deprovision {#deleting-a-tenant-s-files-on-deprovision}

List the disks whose tenant directory `Tenants::deprovision` (and `tenants:drop-database`) should delete:

```rust no_run
use laravel::Application;
use laravel_rust_tenancy::TenancyConfig;

let app = Application::configure()
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.delete_storage_on_deprovision = vec!["local".into(), "public".into()];
    })
    .create();
```

The files are deleted after the database is dropped, and `DeprovisionReport::deleted_storage` lists the disks cleared. It's off by default (an empty list).

Deprovisioning is for database-per-tenant mode. In single-database mode, call `TenantDisk::for_tenant(key, disk)?.delete_all()` when you remove a tenant.

## What's refused {#what-s-refused}

- **Outside a tenant scope**, `storage::disk`, `storage::default_disk` and `storage::path` fail with `NoTenant`.
- **A path that would leave the tenant's prefix** fails with `OutsideTenantStorage` before it reaches the disk: an empty or absolute path, `..` or `.` segments, empty segments (`a//b`), a backslash, or a control character.
- **A disk used in the wrong scope** fails with `TenantStorageMismatch`: a `TenantDisk` made in `acme`'s scope and used in `globex`'s (a value kept in a static, or passed to a task), or used after its scope ended.

::: warning A symbolic link inside a tenant's directory is followed, even to another tenant's files.
On a local disk, something with write access to the disk's directory (a shell, an archive extracted onto the disk, another program) can link one tenant's directory to another's. Use object storage, or a local disk that only the application can write to, and never extract uploaded archives onto it.
:::

## Under the hood

### The prefix {#the-prefix}

The prefix is built from the tenant's **validated key** (`[a-z0-9_-]`, 1 to 64 characters), so a key can never name another directory. The framework refuses some of the paths listed under [What's refused](#what-s-refused) too; the package doesn't rely on it.

### Symbolic links {#symbolic-links}

On a local disk, a symbolic link **inside** a tenant's prefix is followed, including one that points at another tenant's directory on the same disk. One that leads outside the disk's root isn't: the framework opens paths relative to the root. The package never creates links, and the disk API can't, so making one takes write access to the disk's directory by some other means. S3 and compatible buckets have no links. [Known limits](/project/known-limits#both-modes) lists this too.
