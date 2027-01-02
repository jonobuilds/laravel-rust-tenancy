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

`storage::disk` returns a `TenantDisk`. Its methods are the framework's, and each takes a path **relative to the tenant's prefix**:

| To… | Methods |
| --- | --- |
| Write | `put`, `write_stream`, `put_file`, `put_file_as` |
| Read | `get`, `get_with_limit`, `json`, `read_stream`, `download`, `response` |
| Ask about a file | `exists`, `missing`, `size`, `mime_type`, `last_modified`, `metadata` |
| Copy, move and delete | `copy`, `move_to`, `delete`, `delete_many`, `delete_all`, and [to another disk](#between-disks) |
| Work with directories | `files`, `all_files`, `directories`, `all_directories`, `make_directory`, `directory_exists`, `delete_directory` |
| Link to a file | [`url`, `temporary_url`](#urls), and [`storage::file_url`](#serving) |

Paths they return, such as a listing's, are relative to the prefix too, so you can pass them straight back. The one exception is the error of a `delete_many` that couldn't delete some files: `DeleteFailed` names them by their full paths on the disk.

- `storage::default_disk()` is the same for the default disk.
- `storage::path("avatars/1.png")` gives the full path on the disk (`tenants/acme/avatars/1.png`), for code that talks to a disk directly.

## Storing an upload {#uploads}

`put_file` stores an upload under a random name, and `put_file_as` under a name you choose. Both return the path to save:

```rust no_run
use laravel::http::UploadedFile;
use laravel_rust_tenancy::storage;

async fn store_avatar(avatar: &UploadedFile) -> laravel::Result<String> {
    // avatars/7kQ2….png, in tenants/acme/
    storage::disk("public")?.put_file("avatars", avatar).await
}
```

::: warning Don't use the upload's own `store` and `store_as`.
`avatar.store("avatars").disk("public")` writes to the disk itself, outside every tenant's directory. The file is then missing from the tenant's listings, and stays when you delete the tenant's files.
:::

## Copying between disks {#between-disks}

`copy_to_disk` and `move_to_disk` take another `TenantDisk`, and keep the path. `copy_to_disk_as` and `move_to_disk_as` take a new one:

```rust no_run
use laravel_rust_tenancy::storage;

async fn archive_report() -> laravel::Result<()> {
    let local = storage::disk("local")?;
    let archive = storage::disk("s3")?;
    local.move_to_disk(&archive, "reports/2026-11.csv").await
}
```

The file lands in the same tenant's directory on the other disk. Both disks must be the same tenant's, in central code as well, or the call fails with `TenantStorageMismatch`.

## Giving a file to another program {#local-path}

An image library or a command-line program needs a real file. On a local disk, `local_path` gives its absolute path. It's `None` on any other disk:

```rust no_run
use laravel_rust_tenancy::storage;

fn import_file() -> laravel::Result<()> {
    if let Some(path) = storage::disk("local")?.local_path("imports/orders.csv")? {
        println!("reading {}", path.display());
    }
    Ok(())
}
```

`local_path("")` is the tenant's directory. `TenantDisk::path` is something else: the path on the disk, with the prefix, as `storage::path` gives. The checks end where the path is handed over, so don't let the program take file names from a user.

The prefix is `storage_prefix` (`tenants` by default; see [Configuration](/reference/configuration#tenancyconfig)) plus the tenant's validated key.

## Linking to files {#urls}

- `disk.url(path)` is the file's **public URL**, on a disk that serves its files: the `public` disk (served at `/storage`), a local disk mounted `.public()`, or a bucket with a public URL.
- `disk.temporary_url(path, lifetime)` is a **signed URL** that works for `lifetime`, on a mounted local disk or a bucket.

Both are the framework's URLs for the prefixed path. A public URL is public: anyone with it can fetch the file, from any host.

For private files, use a private disk and hand out temporary URLs, or serve them through a tenant route with `disk.download(path)`, which runs inside the tenant's scope.

## Serving files on the tenant's host {#serving}

`storage::routes` serves a disk's files at `/tenant-files`, on each tenant's own host. Mount it inside the group that identifies the tenant:

```rust no_run
use laravel::routing::Router;
use laravel_rust_tenancy::storage;

fn tenant_routes(route: &mut Router) {
    // After InitializeTenancy:
    storage::routes(route, "public");
}

fn logo() -> laravel::Result<String> {
    // https://acme.example.com/tenant-files/logo.png
    storage::file_url("logo.png")
}
```

`acme`'s host serves `acme`'s files and no other tenant's. `storage::file_url` builds the link from anywhere in the tenant's scope, a queued job included, so a theme's images, styles and scripts can come from the tenant's own domain. The disk needs no public URL.

- **Anyone who can open the tenant's host can read every file of the tenant's on that disk.** For files that need a login, put your own middleware on the group, or keep them on another disk.
- A missing file, and a path that would leave the tenant's directory, answer `404`.
- The framework sends files with a `sandbox` policy and `nosniff`, so an uploaded HTML page or SVG can't run scripts on the tenant's host.
- `file_url` has no route prefix. If your tenants are identified by a path, such as `/acme/…`, build the link yourself: `urls::current("/acme/tenant-files/logo.png")`.

Your application's own build, such as Vite's, is the same for every tenant and stays on the framework's asset URLs.

## Giving a tenant a disk of its own {#own-disk}

Some tenants want their files in their own bucket, or in their own region. Name the disk in `tenant_disks`, with a function that finds a tenant's:

```rust no_run
use laravel::Application;
use laravel::config::filesystems::{DiskConfig, S3Disk};
use laravel_rust_tenancy::{TenancyConfig, TenantKey};

# struct Bucket { name: String, region: String, key: String, secret: String }
# async fn bucket_of(_: &TenantKey) -> laravel::Result<Option<Bucket>> { Ok(None) }
async fn uploads(key: TenantKey) -> laravel::Result<Option<DiskConfig>> {
    // `bucket_of` is yours: it reads the tenant's row and decrypts the secret.
    Ok(bucket_of(&key).await?.map(|bucket| {
        S3Disk::new(bucket.name, bucket.region)
            .credentials(bucket.key, bucket.secret)
            .into()
    }))
}

let app = Application::configure()
    .with_config(|config, _env| {
        let tenancy = config.section_mut::<TenancyConfig>();
        tenancy.tenant_disks.add("uploads", uploads);
    })
    .create();
```

Then open the disk with `storage::open`, which is `async` because it looks the tenant's disk up:

```rust no_run
# async fn example() -> laravel::Result<()> {
use laravel_rust_tenancy::storage;

let disk = storage::open("uploads").await?;
disk.put("logo.png", vec![0u8; 4]).await?;
# Ok(()) }
```

A tenant for whom the function returns `None` uses the application's `uploads` disk, from `config.filesystems`. Files keep the `tenants/{key}/` prefix on either.

- **The function runs each time the disk is opened**, as central code. A changed credential is used at once, and the query is yours to cache.
- **Nothing falls back.** If the function fails, so does `open`. `storage::disk("uploads")` and `TenantDisk::for_tenant` can't look anything up, so they fail with `TenantDiskNeedsLookup` rather than use the application's disk. Central code calls `TenantDisk::open(&key, "uploads").await`.
- **Files don't move.** When a tenant gets its own disk, copy its files there first.

`storage::routes`, `tenants:usage` and `delete_storage_on_deprovision` use the tenant's own disk too. It can be any disk the framework has a driver for: a local directory, or an S3-compatible bucket. Laravel Rust has no way to add another driver.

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
- **A disk tenants can have their own of**, opened without the lookup, fails with `TenantDiskNeedsLookup`: see [Giving a tenant a disk of its own](#own-disk).
- **A copy or move to another tenant's disk** fails with `TenantStorageMismatch` too, wherever it runs.

::: warning A symbolic link inside a tenant's directory is followed, even to another tenant's files.
On a local disk, something with write access to the disk's directory (a shell, an archive extracted onto the disk, another program) can link one tenant's directory to another's. Use object storage, or a local disk that only the application can write to, and never extract uploaded archives onto it.
:::

## Under the hood

### The prefix {#the-prefix}

The prefix is built from the tenant's **validated key** (`[a-z0-9_-]`, 1 to 64 characters), so a key can never name another directory. The framework refuses some of the paths listed under [What's refused](#what-s-refused) too; the package doesn't rely on it.

### Symbolic links {#symbolic-links}

On a local disk, a symbolic link **inside** a tenant's prefix is followed, including one that points at another tenant's directory on the same disk. One that leads outside the disk's root isn't: the framework opens paths relative to the root. The package never creates links, and the disk API can't, so making one takes write access to the disk's directory by some other means. S3 and compatible buckets have no links. [Known limits](/project/known-limits#both-modes) lists this too.
