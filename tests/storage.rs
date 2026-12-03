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

use laravel::Application;
use laravel::config::filesystems::LocalDisk;
use laravel::stream::TryStreamExt as _;
use laravel_rust_tenancy::storage::{self, TenantDisk};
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
            "assets",
            LocalDisk::new(root.join("assets").to_str().unwrap())
                .mount("/assets")
                .public(),
        );
    })
    .create()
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
