//! `tenants:usage`: each tenant's database size and, for the disks named, its files. In both
//! modes, on the driver `TENANCY_TEST_DRIVER` selects: sizes that grow with the data (except
//! MySQL's estimate, which the server caches), a missing database, files counted per disk, a
//! tenant that fails reported while the rest go on, and an unknown disk refused.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use laravel::Application;
use laravel::config::filesystems::LocalDisk;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::storage::TenantDisk;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenantKey, Tenants};
use support::{
    Team, TestDriver, database_builder, database_name, database_url, driver, process_key,
    url_or_unreachable, with_keys,
};

fn root(label: &str) -> PathBuf {
    let root = support::sqlite_dir().join(format!("usage_{label}"));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn directory(mut keys: Vec<String>) -> Tenants {
    keys.sort();
    let keys = Arc::new(keys);
    let known = Arc::clone(&keys);
    Tenants::new(
        laravel_rust_tenancy::resolvers::find_with(move |key: TenantKey| {
            let known = Arc::clone(&known);
            async move { Ok(known.contains(&key.to_string()).then(|| Team(key.into()))) }
        })
        .chunk_with(move |after: Option<TenantKey>, limit: NonZeroUsize| {
            let keys = Arc::clone(&keys);
            async move {
                Ok(keys
                    .iter()
                    .filter(|key| {
                        after
                            .as_ref()
                            .is_none_or(|after| key.as_str() > after.as_str())
                    })
                    .take(limit.get())
                    .map(|key| Team(key.clone()))
                    .collect())
            }
        }),
    )
}

fn keys(tag: &str) -> [String; 4] {
    ["a", "b", "c", "d"].map(|label| process_key(&format!("use{tag}{label}")))
}

fn app(mode: Mode, tag: &'static str) -> Application {
    let root = root(tag);
    database_builder(&url_or_unreachable(), move |config| config.mode = mode)
        .with_config(move |config, _env| {
            config
                .filesystems
                .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
        })
        .with_services(move |app| {
            app.instance(directory(keys(tag).to_vec()));
        })
        .create()
}

fn database_app() -> Application {
    app(Mode::Database, "d")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "s")
}

/// Makes a directory unreadable until dropped, so listing the files under it fails.
struct Locked(PathBuf);

impl Locked {
    fn new(path: PathBuf) -> Self {
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("hidden.txt"), "hidden").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        Self(path)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// `tenants:usage` with `args`: standard output must be one JSON array and nothing else.
async fn usage(app: &Application, args: &str, exit: u8) -> Vec<serde_json::Value> {
    let result = app.command(&format!("tenants:usage --json {args}")).await;
    result.assert_exit_code(exit);
    let listed: serde_json::Value = serde_json::from_str(result.output())
        .unwrap_or_else(|error| panic!("not JSON ({error}): {:?}", result.output()));
    listed.as_array().expect("a JSON array").clone()
}

/// Put `a`'s files: two, 15 bytes. `b` has none.
async fn put_files(a: &str) {
    let disk = TenantDisk::for_tenant(&TenantKey::parse(a).unwrap(), "files").unwrap();
    disk.put("x.txt", "hello").await.unwrap();
    disk.put("dir/y.txt", "0123456789").await.unwrap();
}

/// Add `batches` batches of 50 rows of 200 bytes each to `database`'s `notes` table, made if
/// missing.
async fn grow(url: &str, database: &str, batches: usize) {
    let connection = support::direct_connection(url, database);
    connection
        .query(support::q("CREATE TABLE IF NOT EXISTS notes (body TEXT)"))
        .statement()
        .await
        .unwrap();
    let row = format!("('{}')", "x".repeat(200));
    let values = vec![row; 50].join(", ");
    for _ in 0..batches {
        connection
            .query(support::q(&format!(
                "INSERT INTO notes (body) VALUES {values}"
            )))
            .statement()
            .await
            .unwrap();
    }
    connection.close().await;
}

fn bytes(tenant: &serde_json::Value) -> u64 {
    tenant["database_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("a size: {tenant}"))
}

#[laravel::test(app = database_app)]
async fn usage_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("usage_in_database_per_tenant_mode") else {
        return;
    };
    let [a, b, c, d] = keys("d");
    // `c` has no database.
    with_keys(&url, vec![a.clone(), b.clone(), d.clone()], |_| async {
        let config = laravel::config();
        let tenancy = config.section::<TenancyConfig>();
        let name = |key: &str| database_name(tenancy, key);
        grow(&url, &name(&a), 1).await;
        grow(&url, &name(&b), 1).await;
        put_files(&a).await;
        let _locked = Locked::new(root("d").join("tenants").join(&d).join("locked"));

        // `d`'s files can't be listed: it's reported, the run goes on, and exits 1.
        let listed = usage(&app, "--disk=files", 1).await;
        let keys: Vec<&str> = listed.iter().map(|t| t["key"].as_str().unwrap()).collect();
        assert_eq!(keys, [a.as_str(), b.as_str(), c.as_str(), d.as_str()]);
        let [ta, tb, tc, td] = [&listed[0], &listed[1], &listed[2], &listed[3]];
        assert_eq!(ta["database"], name(&a).as_str());
        assert!(bytes(ta) > 0, "{ta}");
        assert_eq!(ta["storage"]["files"]["files"], 2);
        assert_eq!(ta["storage"]["files"]["bytes"], 15);
        assert!(ta["error"].is_null(), "{ta}");
        assert_eq!(tb["storage"]["files"]["files"], 0);
        assert_eq!(tb["storage"]["files"]["bytes"], 0);
        assert_eq!(tc["database"], name(&c).as_str());
        assert!(tc["database_bytes"].is_null(), "no database: {tc}");
        assert!(tc["error"].is_null(), "{tc}");
        assert!(td["error"].is_string(), "{td}");
        app.command("tenants:usage --disk=files")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains(&format!("{d}: failed"))
            .assert_output_contains("files: 2 files, 15 B")
            .assert_output_contains("missing");

        // Without `--disk`, no files are read, and `d` measures fine.
        let listed = usage(&app, "", 0).await;
        assert_eq!(listed[3]["storage"], serde_json::json!({}));

        // The size grows with the data, except on MySQL, whose estimate the server caches.
        if driver() != TestDriver::MySql {
            let before = bytes(&usage(&app, &format!("--tenant={a}"), 0).await[0]);
            grow(&url, &name(&a), 100).await;
            let after = bytes(&usage(&app, &format!("--tenant={a}"), 0).await[0]);
            // A megabyte of rows.
            assert!(after > before + 512 * 1024, "{before} -> {after}");
        }

        // An unknown disk is refused before any tenant is read.
        let refused = app.command("tenants:usage --disk=nowhere").await;
        refused.assert_failed().assert_output_missing(&a);
        TenantDisk::for_tenant(&TenantKey::parse(a.as_str()).unwrap(), "files")
            .unwrap()
            .delete_all()
            .await
            .unwrap();
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn usage_in_single_database_mode(app: Application) {
    if database_url("usage_in_single_database_mode").is_none() {
        return;
    }
    let [a, b, _, d] = keys("s");
    put_files(&a).await;
    let _locked = Locked::new(root("s").join("tenants").join(&d).join("locked"));

    let listed = usage(&app, "--disk=files", 1).await;
    assert_eq!(listed.len(), 4);
    for tenant in &listed {
        assert!(tenant["database"].is_null(), "{tenant}");
        assert!(tenant["database_bytes"].is_null(), "{tenant}");
    }
    assert_eq!(listed[0]["key"], a.as_str());
    assert_eq!(listed[0]["storage"]["files"]["files"], 2);
    assert_eq!(listed[0]["storage"]["files"]["bytes"], 15);
    assert_eq!(listed[1]["key"], b.as_str());
    assert_eq!(listed[1]["storage"]["files"]["files"], 0);
    assert!(listed[3]["error"].is_string());
    app.command(&format!("tenants:usage --disk=files --tenant={a}"))
        .await
        .assert_successful()
        .assert_output_contains("files: 2 files, 15 B")
        .assert_output_missing("Database");
    assert_locked_dir_is_real(&root("s").join("tenants").join(&d).join("locked"));
}

/// The failure above came from the locked directory: it's still there, unreadable.
fn assert_locked_dir_is_real(path: &Path) {
    assert!(std::fs::read_dir(path).is_err());
}
