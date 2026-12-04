//! `tenancy:install`: it writes `src/tenancy.rs` and the tenants' central migration into the
//! application, never overwrites a file (if any is there it writes none), writes nothing on a
//! dry run or for a refused option, and fits the default connection's driver and the mode. On
//! the driver `TENANCY_TEST_DRIVER` selects. That the generated code builds, boots and
//! provisions a tenant is checked by building an application from it, on each driver and mode.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::path::{Path, PathBuf};

use laravel::Application;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::install::Installer;
use support::{TestDriver, database_builder, database_url, driver, url_or_unreachable};

fn base(label: &str) -> PathBuf {
    let base = support::sqlite_dir().join(format!("install_{label}"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn app_in(label: &'static str) -> Application {
    let base = base(label);
    database_builder(&url_or_unreachable(), |_| {})
        .with_providers(|providers| {
            providers.add(Installer);
        })
        .with_config(move |config, _env| config.app.base_path.clone_from(&base))
        .create()
}

fn written(base: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for dir in ["src", "database/tenancy_migrations"] {
        if let Ok(entries) = std::fs::read_dir(base.join(dir)) {
            for entry in entries {
                files.push(format!(
                    "{dir}/{}",
                    entry.unwrap().file_name().to_string_lossy()
                ));
            }
        }
    }
    files.sort();
    files
}

fn read(base: &Path, path: &str) -> String {
    std::fs::read_to_string(base.join(path)).unwrap()
}

fn default_app() -> Application {
    app_in("default")
}

/// The defaults: a `Team` found by `slug`, database per tenant, and the central migration
/// registered with the module-level `migrations!`. A second run writes nothing.
#[laravel::test(app = default_app)]
async fn install_writes_the_module_and_the_migration_once(app: Application) {
    if database_url("install_writes_the_module_and_the_migration_once").is_none() {
        return;
    }
    let base = laravel::config().app.base_path.clone();
    let central = laravel::config().database.default.clone();
    app.command("tenancy:install")
        .await
        .assert_successful()
        .assert_error_output_contains("Wrote `src/tenancy.rs`")
        .assert_output_contains("tenancy::configure(")
        .assert_output_contains(&format!("DB_CACHE_CONNECTION={central}"))
        .assert_output_contains(&format!("SESSION_CONNECTION={central}"));
    let files = written(&base);
    assert_eq!(files.len(), 2, "{files:?}");
    assert_eq!(files[1], "src/tenancy.rs");
    assert!(
        files[0].starts_with("database/tenancy_migrations/")
            && files[0].ends_with("_create_teams_table.rs"),
        "{files:?}"
    );

    let module = read(&base, "src/tenancy.rs");
    for expected in [
        "laravel::db::migrations!(fn central_migrations = \"database/tenancy_migrations\");",
        "#[model(table = \"teams\")]",
        "pub struct Team {",
        "pub slug: String,",
        "pub database_identity: Option<String>,",
        "pub Teams, Team, slug, identity = database_identity",
        "providers.add(TenancyServiceProvider);",
        ".with_migrations(central_migrations())",
        "tenancy.mode = Mode::Database;",
        ".unwrap_or_else(|| \"tenant_\".into());",
        ".unwrap_or_else(|| \"localhost\".into())",
        "config.cache.default = \"tenant\".into();",
        "app.instance(Tenants::new(Teams));",
    ] {
        assert!(
            module.contains(expected),
            "missing {expected:?} in:\n{module}"
        );
    }
    // SQLite needs a directory for the tenants' files, absolute; the servers don't.
    assert_eq!(
        module.contains("tenancy.sqlite_directory = std::path::absolute(base_path.join(\"database/tenants\")).ok();"),
        driver() == TestDriver::Sqlite,
        "{module}"
    );
    let migration = read(&base, &files[0]);
    for expected in [
        ".create(\"teams\", |table| {",
        "table.string(\"slug\").length(64).unique();",
        "table.string(\"database_identity\").length(64).nullable();",
    ] {
        assert!(
            migration.contains(expected),
            "missing {expected:?} in:\n{migration}"
        );
    }

    // Again: nothing is overwritten, and no second migration is added.
    std::fs::write(base.join("src/tenancy.rs"), "// mine").unwrap();
    app.command("tenancy:install")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains(&format!(
            "nothing was written: {} and src/tenancy.rs are there already",
            files[0]
        ));
    assert_eq!(read(&base, "src/tenancy.rs"), "// mine");
    assert_eq!(written(&base), files);
    // Without the module, the table's migration under any date still stops it.
    std::fs::remove_file(base.join("src/tenancy.rs")).unwrap();
    app.command("tenancy:install")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains(&format!("nothing was written: {} is there", files[0]));
    assert_eq!(written(&base), files[..1]);
}

fn options_app() -> Application {
    app_in("options")
}

/// Other names, single-database mode, a dry run, and the options it refuses.
#[laravel::test(app = options_app)]
async fn install_takes_names_and_refuses_bad_ones(app: Application) {
    if database_url("install_takes_names_and_refuses_bad_ones").is_none() {
        return;
    }
    let base = laravel::config().app.base_path.clone();

    // Refused before anything is written.
    for refused in [
        "--model=shop",
        "--model=Shop --finder=Shop",
        "--key=id",
        "--key=Handle",
        "--table=shops;",
        "--prefix=",
        "--prefix=a-b",
        "--central-domain=a/b",
        "--central-domain=a,b",
        "--central-domain=",
    ] {
        app.command(&format!("tenancy:install {refused}"))
            .await
            .assert_exit_code(1);
        assert_eq!(written(&base), Vec::<String>::new(), "{refused}");
    }

    // A dry run prints the files and writes none.
    app.command("tenancy:install --model=Shop --dry-run")
        .await
        .assert_successful()
        .assert_output_contains("// src/tenancy.rs")
        .assert_output_contains("pub struct Shop {")
        .assert_error_output_contains("nothing was written");
    assert_eq!(written(&base), Vec::<String>::new());

    app.command(
        "tenancy:install --model=StoreFront --key=handle --single-database \
         --central-domain=shop.test --central-domain=admin.shop.test",
    )
    .await
    .assert_successful()
    .assert_output_missing("DB_CACHE_CONNECTION")
    .assert_output_contains("tenant_id` column");
    let files = written(&base);
    assert!(
        files[0].ends_with("_create_store_fronts_table.rs"),
        "{files:?}"
    );
    let module = read(&base, "src/tenancy.rs");
    for expected in [
        "#[model(table = \"store_fronts\")]",
        "pub struct StoreFront {",
        "pub handle: String,",
        "pub StoreFronts, StoreFront, handle\n",
        "tenancy.mode = Mode::SingleDatabase;",
        ".unwrap_or_else(|| \"shop.test,admin.shop.test\".into())",
    ] {
        assert!(
            module.contains(expected),
            "missing {expected:?} in:\n{module}"
        );
    }
    for unexpected in [
        "database_identity",
        "tenant_template",
        "database_prefix",
        "StoreConfig",
    ] {
        assert!(!module.contains(unexpected), "{unexpected:?} in:\n{module}");
    }
    assert!(!read(&base, &files[0]).contains("database_identity"));
}
