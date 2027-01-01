//! `logs::TenantLogFiles`: each tenant's lines in files of its own.

#![allow(missing_docs)]

mod support;

use std::path::{Path, PathBuf};

use laravel_rust_tenancy::logs::TenantLogFiles;
use laravel_rust_tenancy::tenancy;
use support::Team;
use tracing_subscriber::layer::SubscriberExt as _;

fn team(key: &str) -> Team {
    Team(key.to_owned())
}

/// All the tenant's files, one after the other.
fn log_of(directory: &Path, tenant: &str) -> String {
    let Ok(files) = std::fs::read_dir(directory.join(tenant)) else {
        return String::new();
    };
    let mut paths: Vec<PathBuf> = files.map(|file| file.unwrap().path()).collect();
    paths.sort();
    paths
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

#[test]
fn each_tenants_lines_go_to_its_own_files() {
    let directory = support::sqlite_dir().join(format!("logs_{}", std::process::id()));
    let old = directory.join("acme");
    std::fs::create_dir_all(&old).unwrap();
    for name in [
        "laravel.2020-01-01.log",
        "laravel.2020-01-02.log",
        "notes.log",
    ] {
        std::fs::write(old.join(name), "").unwrap();
    }
    let subscriber = tracing_subscriber::registry().with(TenantLogFiles::new(&directory).days(2));
    tracing::subscriber::with_default(subscriber, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            tracing::info!("central line");
            tenancy::run(&team("acme"), async {
                tracing::info!(invoice = 42, "first\nforged: line\u{1b}[2J");
                tracing::debug!("too quiet");
                tenancy::run(&team("globex"), async { tracing::warn!("inner") })
                    .await
                    .unwrap();
                tracing::info_span!("tenant", tenant = "globex")
                    .in_scope(|| tracing::error!("not the package's span"));
            })
            .await
            .unwrap();
        });
    });

    let acme = log_of(&directory, "acme");
    assert!(
        acme.contains(" INFO tenant_logs: first\n    forged: line\\u{1b}[2J invoice=42\n"),
        "{acme}"
    );
    assert!(
        acme.contains("ERROR tenant_logs: not the package's span\n"),
        "{acme}"
    );
    for other in ["central line", "too quiet", "inner"] {
        assert!(!acme.contains(other), "{acme}");
    }
    let globex = log_of(&directory, "globex");
    assert!(globex.contains(" WARN tenant_logs: inner\n"), "{globex}");
    assert_eq!(globex.lines().count(), 1, "{globex}");

    // Two days are kept, and what isn't a log file of the layer's stays.
    assert!(!old.join("laravel.2020-01-01.log").exists());
    assert!(old.join("laravel.2020-01-02.log").exists());
    assert!(old.join("notes.log").exists());
    std::fs::remove_dir_all(&directory).unwrap();
}
