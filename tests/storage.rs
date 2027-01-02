//! Tenant storage (0.1.0-beta.4): each tenant's files under their own prefix on a framework disk.
//! Files aren't in the database, so these run the same on every driver; the deprovision test
//! uses the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::config::filesystems::LocalDisk;
use laravel::http::client::Attachment;
use laravel::http::{Request, UploadedFile};
use laravel::storage::Bytes;
use laravel::stream::{self, TryStreamExt as _};
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{PathResolver, SubdomainResolver, find_with};
use laravel_rust_tenancy::storage::{self, TenantDisk, TenantDisks};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy};
use support::{Team, database_url, url_or_unreachable};

fn root() -> std::path::PathBuf {
    let root = support::sqlite_dir().join("storage");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn app() -> Application {
    let root = root();
    support::database_builder(&url_or_unreachable(), |config| {
        config.delete_storage_on_deprovision = vec!["files".into()];
    })
    .with_config(move |config, _env| {
        config
            .filesystems
            .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
    })
    .with_services(|app| {
        app.instance(Tenants::new(laravel_rust_tenancy::resolvers::find_with(
            |key: TenantKey| async move { Ok(Some(Team(key.into()))) },
        )));
    })
    .create()
}

fn single_app() -> Application {
    let root = root();
    support::database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
        config.central_domains = vec!["saas.test".into()];
    })
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_config(move |config, _env| {
        config
            .filesystems
            .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
        config.filesystems.add_disk(
            "archive",
            LocalDisk::new(root.join("archive").to_str().unwrap()),
        );
        config.filesystems.add_disk(
            "assets",
            LocalDisk::new(root.join("assets").to_str().unwrap())
                .mount("/assets")
                .public(),
        );
    })
    .with_routing(|routing, _config| {
        routing.routes(|route| {
            route.post("/upload", upload);
            route
                .middleware(InitializeTenancy::new(
                    SubdomainResolver::new(),
                    find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
                ))
                .group(|route| storage::routes(route, "files"));
            // Identified by the path, which has a parameter of its own.
            route.prefix("/{tenant}").group(|route| {
                route
                    .middleware(InitializeTenancy::new(
                        PathResolver,
                        find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
                    ))
                    .group(|route| storage::routes(route, "files"));
            });
        });
    })
    .create()
}

/// The upload of the last request to `/upload`: only a request can make one.
static UPLOAD: Mutex<Option<UploadedFile>> = Mutex::new(None);

#[derive(serde::Deserialize, laravel::validation::Validate)]
#[validate(anyone)]
struct Upload {
    #[validate(required)]
    file: UploadedFile,
}

async fn upload(request: Request) -> laravel::Result<&'static str> {
    let file = request.validate::<Upload>().await?.file;
    *UPLOAD.lock().unwrap() = Some(file);
    Ok("kept")
}

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn outside(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::OutsideTenantStorage { .. })
    })
}

fn mismatch(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::TenantStorageMismatch { .. })
    })
}

async fn files_of(disk: &TenantDisk) -> Vec<String> {
    let mut files: Vec<String> = disk.all_files("").unwrap().try_collect().await.unwrap();
    files.sort();
    files
}

/// Single-database mode needs no tenant database, so the scoping is exercised without one.
#[laravel::test(app = single_app)]
async fn each_tenant_keeps_its_files_under_its_own_prefix(_app: Application) {
    let (a, b) = (
        Team(support::unique_key("sta")),
        Team(support::unique_key("stb")),
    );
    let (a_disk, b_disk) = (
        Box::pin(tenancy::run(&a, async { storage::disk("files") }))
            .await
            .unwrap()
            .unwrap(),
        Box::pin(tenancy::run(&b, async { storage::disk("files") }))
            .await
            .unwrap()
            .unwrap(),
    );
    assert_eq!(a_disk.prefix(), format!("tenants/{}/", a.0));

    Box::pin(tenancy::run(&a, async {
        a_disk.put("notes/1.txt", "A's").await.unwrap();
        assert_eq!(
            storage::path("notes/1.txt").unwrap(),
            format!("tenants/{}/notes/1.txt", a.0)
        );
        // The same relative path for B lands elsewhere.
    }))
    .await
    .unwrap();
    Box::pin(tenancy::run(&b, async {
        assert!(!b_disk.exists("notes/1.txt").await.unwrap());
        b_disk.put("notes/1.txt", "B's").await.unwrap();
        assert_eq!(b_disk.get("notes/1.txt").await.unwrap(), "B's");
    }))
    .await
    .unwrap();
    Box::pin(tenancy::run(&a, async {
        assert_eq!(a_disk.get("notes/1.txt").await.unwrap(), "A's");
        assert_eq!(files_of(&a_disk).await, ["notes/1.txt"]);
    }))
    .await
    .unwrap();
    // On the disk itself.
    assert!(root().join(format!("tenants/{}/notes/1.txt", a.0)).exists());
    assert!(root().join(format!("tenants/{}/notes/1.txt", b.0)).exists());

    // Asset URLs: the framework's URL for the prefixed path, and the same path checks.
    Box::pin(tenancy::run(&a, async {
        let assets = storage::disk("assets").unwrap();
        let url = assets.url("logo.png").await.unwrap();
        assert!(
            url.ends_with(&format!("/assets/tenants/{}/logo.png", a.0)),
            "{url}"
        );
        assert!(outside(&assets.url("../logo.png").await.unwrap_err()));
        let temporary = assets
            .temporary_url("logo.png", std::time::Duration::from_secs(60))
            .await
            .unwrap();
        assert!(
            temporary.contains(&format!("/assets/tenants/{}/logo.png", a.0)),
            "{temporary}"
        );
    }))
    .await
    .unwrap();

    // Traversal out of the prefix, in every spelling.
    Box::pin(tenancy::run(&a, async {
        for path in [
            "../x",
            &format!("../{}/notes/1.txt", b.0),
            "a/../../x",
            "/etc/passwd",
            "",
            "a//b",
            "./a",
            "a\\..\\..\\x",
            "a/\u{0}",
        ] {
            let error = a_disk.get(path).await.unwrap_err();
            assert!(outside(&error), "{path:?}: {error:?}");
            assert!(outside(&storage::path(path).unwrap_err()), "{path:?}");
            assert!(
                outside(&a_disk.put(path, "x").await.unwrap_err()),
                "{path:?}"
            );
            assert!(
                outside(&a_disk.copy("notes/1.txt", path).await.unwrap_err()),
                "{path:?}"
            );
        }
    }))
    .await
    .unwrap();

    // Outside a tenant scope.
    assert!(is(&storage::disk("files").unwrap_err(), |error| matches!(
        error,
        TenancyError::NoTenant
    )));
    assert!(is(&storage::path("x").unwrap_err(), |error| matches!(
        error,
        TenancyError::NoTenant
    )));
    // A disk made in A's scope, used outside it or in B's: refused.
    assert!(mismatch(&a_disk.get("notes/1.txt").await.unwrap_err()));
    Box::pin(tenancy::run(&b, async {
        assert!(mismatch(&a_disk.get("notes/1.txt").await.unwrap_err()));
        assert!(mismatch(&a_disk.files("").err().expect("refused")));
    }))
    .await
    .unwrap();

    // Central code names the tenant: usable centrally and in A's scope, not in B's.
    let key_a = TenantKey::parse(&a.0).unwrap();
    let central = TenantDisk::for_tenant(&key_a, "files").unwrap();
    assert_eq!(central.get("notes/1.txt").await.unwrap(), "A's");
    Box::pin(tenancy::central(async {
        assert_eq!(central.get("notes/1.txt").await.unwrap(), "A's");
    }))
    .await;
    Box::pin(tenancy::run(&b, async {
        assert!(mismatch(&central.get("notes/1.txt").await.unwrap_err()));
    }))
    .await
    .unwrap();

    central.delete_all().await.unwrap();
    assert!(!root().join(format!("tenants/{}", a.0)).exists());
    assert!(root().join(format!("tenants/{}/notes/1.txt", b.0)).exists());
}

/// The rest of the framework's disk methods, inside the prefix and refused outside it.
#[laravel::test(app = single_app)]
async fn every_disk_method_stays_inside_the_prefix(app: Application) {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Settings {
        theme: String,
    }

    app.post("/upload")
        .attach(
            "file",
            Attachment::from_data(b"%PDF-1.7 A's".to_vec(), "../../evil.pdf"),
        )
        .await
        .assert_status(200);
    let file = UPLOAD.lock().unwrap().take().expect("an upload");
    let file = &file;

    let (a, b) = (
        Team(support::unique_key("sta")),
        Team(support::unique_key("stb")),
    );
    let prefix = format!("tenants/{}", a.0);
    let on_disk = |path: &str| root().join(&prefix).join(path);
    let in_archive = |path: &str| root().join("archive").join(&prefix).join(path);

    let a_disk = &Box::pin(tenancy::run(&a, async {
        let disk = storage::disk("files").unwrap();
        let archive = storage::disk("archive").unwrap();

        // Writing: a stream, and an upload under a random or a chosen name. The paths returned
        // are relative to the prefix, so they can be passed straight back.
        let chunks =
            ["{\"theme\":", "\"dark\"}"].map(|chunk| Ok::<_, laravel::Error>(Bytes::from(chunk)));
        disk.write_stream("settings.json", stream::iter(chunks))
            .await
            .unwrap();
        assert!(on_disk("settings.json").exists());
        let random = disk.put_file("docs", file).await.unwrap();
        assert!(
            random.starts_with("docs/") && random.split('.').next_back() == Some("pdf"),
            "{random}"
        );
        assert_eq!(disk.get(&random).await.unwrap(), "%PDF-1.7 A's");
        assert!(on_disk(&random).exists());
        let at_root = disk.put_file("", file).await.unwrap();
        assert!(!at_root.contains('/'), "{at_root}");
        assert!(on_disk(&at_root).exists());
        assert_eq!(
            disk.put_file_as("docs/", file, "contract.pdf")
                .await
                .unwrap(),
            "docs/contract.pdf"
        );
        assert_eq!(
            disk.put_file_as("", file, "2026/contract.pdf")
                .await
                .unwrap(),
            "2026/contract.pdf"
        );
        assert!(on_disk("2026/contract.pdf").exists());

        // Reading.
        let settings: Settings = disk.json("settings.json").await.unwrap();
        assert_eq!(settings.theme, "dark");
        assert_eq!(
            disk.get_with_limit("docs/contract.pdf", 12).await.unwrap(),
            "%PDF-1.7 A's"
        );
        assert!(disk.get_with_limit("docs/contract.pdf", 11).await.is_err());
        assert_eq!(
            disk.mime_type("docs/contract.pdf")
                .await
                .unwrap()
                .as_deref(),
            Some("application/pdf")
        );
        assert!(disk.last_modified("settings.json").await.unwrap().is_some());

        // Directories.
        assert!(!disk.directory_exists("empty/inner").await.unwrap());
        disk.make_directory("empty/inner").await.unwrap();
        assert!(disk.directory_exists("empty/inner").await.unwrap());
        assert!(on_disk("empty/inner").is_dir());
        let mut directories: Vec<String> = disk
            .all_directories("")
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        directories.sort();
        assert_eq!(directories, ["2026", "docs", "empty", "empty/inner"]);
        let inner: Vec<String> = disk
            .all_directories("empty")
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(inner, ["empty/inner"]);

        // The real path, for other programs: the framework's `Disk::path`.
        assert_eq!(
            disk.local_path("settings.json").unwrap(),
            Some(on_disk("settings.json"))
        );
        assert_eq!(disk.local_path("").unwrap(), Some(root().join(&prefix)));

        // To another disk, in the same tenant's prefix there.
        disk.copy_to_disk(&archive, "settings.json").await.unwrap();
        disk.copy_to_disk_as(&archive, "settings.json", "old/settings.json")
            .await
            .unwrap();
        assert!(in_archive("settings.json").exists() && in_archive("old/settings.json").exists());
        assert!(disk.exists("settings.json").await.unwrap());
        disk.move_to_disk(&archive, "docs/contract.pdf")
            .await
            .unwrap();
        assert!(in_archive("docs/contract.pdf").exists());
        assert!(!disk.exists("docs/contract.pdf").await.unwrap());
        disk.move_to_disk_as(&archive, "2026/contract.pdf", "old/contract.pdf")
            .await
            .unwrap();
        assert!(in_archive("old/contract.pdf").exists());
        assert!(!disk.exists("2026/contract.pdf").await.unwrap());

        // Several files at once: the ones that aren't there are skipped, and one path out of the
        // prefix deletes none of them.
        for path in ["many/1", "many/2", "many/3"] {
            disk.put(path, "x").await.unwrap();
        }
        let error = disk.delete_many(["many/1", "../x"]).await.unwrap_err();
        assert!(outside(&error), "{error:?}");
        assert!(disk.exists("many/1").await.unwrap());
        disk.delete_many(vec!["many/1".to_owned(), "many/2".into(), "many/9".into()])
            .await
            .unwrap();
        assert!(!on_disk("many/1").exists() && !on_disk("many/2").exists());
        assert!(on_disk("many/3").exists());
        disk.delete_many([""; 0]).await.unwrap();

        // Paths out of the prefix, in each argument that takes one.
        for path in [
            "../x",
            "/etc/passwd",
            "a/../../x",
            "a//b",
            "./a",
            "a\\..\\x",
            "a/\u{0}",
        ] {
            let refused = [
                disk.json::<Settings>(path).await.err(),
                disk.get_with_limit(path, 10).await.err(),
                disk.write_stream(path, stream::iter([Ok::<_, laravel::Error>(Bytes::new())]))
                    .await
                    .err(),
                disk.put_file(path, file).await.err(),
                disk.put_file_as(path, file, "x").await.err(),
                disk.put_file_as("docs", file, path).await.err(),
                disk.put_file_as("", file, path).await.err(),
                disk.mime_type(path).await.err(),
                disk.last_modified(path).await.err(),
                disk.directory_exists(path).await.err(),
                disk.make_directory(path).await.err(),
                disk.delete_many(["many/3", path]).await.err(),
                disk.all_directories(path).err(),
                disk.local_path(path).err(),
                disk.copy_to_disk(&archive, path).await.err(),
                disk.copy_to_disk_as(&archive, path, "x").await.err(),
                disk.copy_to_disk_as(&archive, "settings.json", path)
                    .await
                    .err(),
                disk.move_to_disk(&archive, path).await.err(),
                disk.move_to_disk_as(&archive, path, "x").await.err(),
                disk.move_to_disk_as(&archive, "settings.json", path)
                    .await
                    .err(),
            ];
            for (method, error) in refused.iter().enumerate() {
                let error = error.as_ref().expect("refused");
                assert!(outside(error), "{path:?}, {method}: {error:?}");
            }
        }
        // The whole prefix isn't a file, or a directory to make.
        assert!(outside(&disk.make_directory("").await.unwrap_err()));
        assert!(outside(&disk.directory_exists("").await.unwrap_err()));
        assert!(outside(&disk.delete_many([""]).await.unwrap_err()));
        assert!(disk.exists("many/3").await.unwrap());
        assert!(outside(
            &disk.put_file_as("docs", file, "").await.unwrap_err()
        ));
        assert!(outside(&disk.copy_to_disk(&archive, "").await.unwrap_err()));
        disk
    }))
    .await
    .unwrap();

    // Another tenant's scope, and none: refused by every method.
    let wrong_scope = async |archive: &TenantDisk| {
        let refused = [
            a_disk.json::<Settings>("settings.json").await.err(),
            a_disk.get_with_limit("settings.json", 100).await.err(),
            a_disk
                .write_stream("x", stream::iter([Ok::<_, laravel::Error>(Bytes::new())]))
                .await
                .err(),
            a_disk.put_file("docs", file).await.err(),
            a_disk.put_file("", file).await.err(),
            a_disk.put_file_as("", file, "x").await.err(),
            a_disk.mime_type("settings.json").await.err(),
            a_disk.last_modified("settings.json").await.err(),
            a_disk.directory_exists("empty").await.err(),
            a_disk.make_directory("x").await.err(),
            a_disk.delete_many(["settings.json"]).await.err(),
            a_disk.delete_many([""; 0]).await.err(),
            a_disk.all_directories("").err(),
            a_disk.local_path("settings.json").err(),
            a_disk.local_path("").err(),
            a_disk.copy_to_disk(archive, "settings.json").await.err(),
            a_disk
                .copy_to_disk_as(archive, "settings.json", "x")
                .await
                .err(),
            a_disk.move_to_disk(archive, "settings.json").await.err(),
            a_disk
                .move_to_disk_as(archive, "settings.json", "x")
                .await
                .err(),
        ];
        for (method, error) in refused.iter().enumerate() {
            let error = error.as_ref().expect("refused");
            assert!(mismatch(error), "{method}: {error:?}");
        }
    };
    let key = |team: &Team| TenantKey::parse(&team.0).unwrap();
    let a_archive = TenantDisk::for_tenant(&key(&a), "archive").unwrap();
    Box::pin(wrong_scope(&a_archive)).await;
    Box::pin(tenancy::run(&b, async {
        // B's own disk is in scope, and still can't be given A's files.
        Box::pin(wrong_scope(&storage::disk("archive").unwrap())).await;
        Box::pin(wrong_scope(&a_archive)).await;
        // Nor can B's files be sent into A's prefix.
        let own = storage::disk("files").unwrap();
        own.put("settings.json", "B's").await.unwrap();
        for error in [
            own.copy_to_disk(a_disk, "settings.json").await.unwrap_err(),
            own.move_to_disk(&a_archive, "settings.json")
                .await
                .unwrap_err(),
        ] {
            assert!(mismatch(&error), "{error:?}");
        }
    }))
    .await
    .unwrap();

    // Central code holds both tenants' disks, and no scope tells them apart: a copy between them
    // is refused, and one within a tenant isn't.
    let a_files = TenantDisk::for_tenant(&key(&a), "files").unwrap();
    let b_archive = TenantDisk::for_tenant(&key(&b), "archive").unwrap();
    for error in [
        a_files.copy_to_disk(&b_archive, "settings.json").await,
        a_files
            .copy_to_disk_as(&b_archive, "settings.json", "x")
            .await,
        a_files.move_to_disk(&b_archive, "settings.json").await,
        a_files
            .move_to_disk_as(&b_archive, "settings.json", "x")
            .await,
    ] {
        let error = error.unwrap_err();
        assert!(mismatch(&error), "{error:?}");
    }
    assert!(!root().join("archive/tenants").join(&b.0).exists());
    a_files
        .move_to_disk_as(&a_archive, "settings.json", "moved.json")
        .await
        .unwrap();
    assert!(in_archive("moved.json").exists() && !on_disk("settings.json").exists());

    for disk in [
        &a_files,
        &a_archive,
        &TenantDisk::for_tenant(&key(&b), "files").unwrap(),
    ] {
        disk.delete_all().await.unwrap();
    }
}

/// Deprovisioning deletes the tenant's prefix on the configured disks, and nothing else.
#[laravel::test(app = app)]
async fn deprovision_can_delete_the_tenants_files(_app: Application) {
    let Some(url) = database_url("deprovision_can_delete_the_tenants_files") else {
        return;
    };
    support::with_tenants(&url, &["stdel", "stkeep"], |teams| async move {
        let (gone, kept) = (teams[0].clone(), teams[1].clone());
        for team in [&gone, &kept] {
            Box::pin(tenancy::run(team, async {
                storage::disk("files")?.put("a/b.txt", "x").await
            }))
            .await
            .unwrap()
            .unwrap();
        }
        let report = laravel::resolve::<Tenants>()
            .await
            .unwrap()
            .deprovision(&gone)
            .await
            .unwrap();
        assert_eq!(report.deleted_storage, ["files"]);
        assert!(!root().join(format!("tenants/{}", gone.0)).exists());
        assert!(root().join(format!("tenants/{}/a/b.txt", kept.0)).exists());
    })
    .await;
}

/// An application whose prefix isn't written as the framework writes paths.
fn untidy_app(prefix: &'static str) -> Application {
    let root = root();
    support::database_builder(&support::unreachable_url(), move |config| {
        config.mode = Mode::SingleDatabase;
        config.storage_prefix = prefix.into();
    })
    .with_config(move |config, _env| {
        config
            .filesystems
            .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
    })
    .create()
}

/// What a disk lists can be passed straight back to it.
async fn lists_relative_paths(key: &str) {
    tenancy::run(&Team(key.into()), async {
        let disk = storage::disk("files").unwrap();
        disk.put("a/b.txt", "x").await.unwrap();
        assert_eq!(
            disk.path("a/b.txt").unwrap(),
            format!("untidy/tenants/{key}/a/b.txt")
        );
        let listed: Vec<String> = disk
            .all_directories("")
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(listed, ["a"]);
        assert_eq!(files_of(&disk).await, ["a/b.txt"]);
        assert_eq!(disk.get("a/b.txt").await.unwrap(), "x");
        disk.delete_all().await.unwrap();
    })
    .await
    .unwrap();
}

fn doubled_slash_app() -> Application {
    untidy_app("/untidy//tenants/")
}

#[laravel::test(app = doubled_slash_app)]
async fn listings_are_relative_when_the_prefix_doubles_a_slash(_app: Application) {
    lists_relative_paths("doubled").await;
}

fn dotted_app() -> Application {
    untidy_app("./untidy/./tenants")
}

#[laravel::test(app = dotted_app)]
async fn listings_are_relative_when_the_prefix_has_a_dot(_app: Application) {
    lists_relative_paths("dotted").await;
}

/// `storage::routes` serves the tenant of the request's host its own files only.
#[laravel::test(app = single_app)]
async fn a_tenants_host_serves_its_own_files(app: Application) {
    let (a, b) = (
        Team(support::unique_key("srva").replace('_', "-")),
        Team(support::unique_key("srvb").replace('_', "-")),
    );
    let url = Box::pin(tenancy::run(&a, async {
        let disk = storage::disk("files").unwrap();
        disk.put("logos/my logo.svg", "<svg>A</svg>").await.unwrap();
        assert!(outside(&storage::file_url("../x").unwrap_err()));
        storage::file_url("logos/my logo.svg").unwrap()
    }))
    .await
    .unwrap();
    assert_eq!(
        url,
        format!("http://{}.saas.test/tenant-files/logos/my%20logo.svg", a.0)
    );
    assert!(storage::file_url("logo.png").is_err(), "no tenant");

    let response = app.get(&url).await;
    response
        .assert_ok()
        .assert_see("<svg>A</svg>")
        .assert_header("x-content-type-options", "nosniff")
        .assert_header("content-security-policy", "sandbox; default-src 'none'");
    let by_path = |key: &str| format!("http://saas.test/{key}/tenant-files/logos/my%20logo.svg");
    app.get(by_path(&a.0))
        .await
        .assert_ok()
        .assert_see("<svg>A</svg>");
    app.get(by_path(&b.0)).await.assert_not_found();
    // The same path on another tenant's host, and paths that climb out of the directory.
    let other = format!("http://{}.saas.test/tenant-files", b.0);
    app.get(format!("{other}/logos/my%20logo.svg"))
        .await
        .assert_not_found();
    for path in [
        format!("..%2F{}%2Flogos%2Fmy%20logo.svg", a.0),
        format!("%2e%2e/{}/logos/my%20logo.svg", a.0),
        "a%00b".into(),
        "a%5Cb".into(),
    ] {
        app.get(format!("{other}/{path}")).await.assert_not_found();
    }
    Box::pin(tenancy::run(&a, async {
        storage::disk("files").unwrap().delete_all().await.unwrap();
    }))
    .await
    .unwrap();
}

/// Where the tenants whose key starts with `own` keep their `own` disk.
fn own_root(key: &str) -> std::path::PathBuf {
    root().join("their-own").join(key)
}

/// The disk `own`: of their own for some tenants, in an account of theirs.
fn own_disks() -> TenantDisks {
    let mut disks = TenantDisks::default();
    disks.add("own", |key: TenantKey| async move {
        assert!(tenancy::current_key().is_none(), "it runs centrally");
        if key.as_str().starts_with("broken") {
            return Err(laravel::Error::msg("the lookup failed"));
        }
        Ok(key
            .as_str()
            .starts_with("own")
            .then(|| LocalDisk::new(own_root(key.as_str()).to_str().unwrap()).into()))
    });
    disks
}

fn own_disks_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.tenant_disks = own_disks();
        config.delete_storage_on_deprovision = vec!["own".into()];
    })
    .with_config(|config, _env| {
        config.filesystems.add_disk(
            "own",
            LocalDisk::new(root().join("not-theirs").to_str().unwrap()),
        );
        config.filesystems.add_disk(
            "other",
            LocalDisk::new(root().join("other").to_str().unwrap()),
        );
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

/// A tenant's own disk is used for it alone, with its prefix, and never given up for the shared
/// one: not by a lookup that fails, nor by the functions that don't look it up. Deprovisioning
/// deletes the files on it.
#[laravel::test(app = own_disks_app)]
async fn a_tenant_can_have_its_own_disk(_app: Application) {
    let Some(url) = database_url("a_tenant_can_have_its_own_disk") else {
        return;
    };
    let needs_lookup = |error: laravel::Error| {
        is(&error, |error| {
            matches!(error, TenancyError::TenantDiskNeedsLookup { .. })
        })
    };
    support::with_tenants(&url, &["own", "shared", "broken"], |teams| async move {
        let [own, shared, broken] = [&teams[0], &teams[1], &teams[2]];
        let keys = [own, shared].map(|team| TenantKey::parse(&team.0).unwrap());
        let on_own = own_root(&own.0).join(format!("tenants/{}/a", own.0));
        let on_shared = root().join(format!("not-theirs/tenants/{}/a", shared.0));

        for team in [own, shared] {
            Box::pin(tenancy::run(team, async {
                let disk = storage::open("own").await.unwrap();
                disk.put("a", "x").await.unwrap();
                assert!(outside(&disk.put("../a", "x").await.unwrap_err()));
                assert!(needs_lookup(storage::disk("own").unwrap_err()));
                // A disk that isn't in the list is as before.
                storage::disk("other").unwrap();
                storage::open("other").await.unwrap();
            }))
            .await
            .unwrap();
        }
        assert!(on_own.exists());
        assert!(on_shared.exists());
        assert!(
            !root()
                .join(format!("not-theirs/tenants/{}", own.0))
                .exists()
        );

        let error = tenancy::run(broken, storage::open("own"))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("the lookup failed"), "{error}");
        assert!(storage::open("own").await.is_err(), "no tenant");

        // Central code.
        assert!(needs_lookup(
            TenantDisk::for_tenant(&keys[0], "own").unwrap_err()
        ));
        let disk = TenantDisk::open(&keys[0], "own").await.unwrap();
        assert!(disk.exists("a").await.unwrap());

        let tenants = laravel::resolve::<Tenants>().await.unwrap();
        tenants.deprovision(own).await.unwrap();
        assert!(!on_own.exists());
        assert!(on_shared.exists());
    })
    .await;
}
