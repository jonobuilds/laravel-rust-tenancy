//! Laravel Rust 0.4's transaction helpers with tenant connections: `db::in_transaction()`,
//! `db::observe_transaction()`, and SQLite's `BEGIN IMMEDIATE` beside the tenant migration lock.
//!
//! - `db::in_transaction()` checks the default connection, which inside a tenant scope in
//!   database-per-tenant mode is the tenant's: a central transaction open around the scope isn't
//!   the tenant's, and the tenant's writes don't join it. In single-database mode the tenant
//!   uses the central connection, so they do.
//! - `db::observe_transaction()` reports the innermost transaction on any connection, as the
//!   framework documents, so inside a tenant scope nested in a central transaction it can
//!   observe that central transaction even when the tenant's queries don't join it.
//! - On SQLite, a tenant's write transaction (`BEGIN IMMEDIATE`) makes a migration of that
//!   tenant wait for it, then succeed; the migration lock is in a file of its own.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::time::Duration;

use laravel::Application;
use laravel::db::{self, Transaction, TransactionOutcome};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::{Mode, tenancy, tenant_migration};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name, with_keys,
};

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tx_{test}")))
}

fn app(test: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(test)),
        move |config| {
            config.mode = mode;
        },
    )
    .create()
}

async fn count(table: &str) -> i64 {
    support::scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .await
        .parse()
        .unwrap()
}

/// Tenants whose `db::after_commit` callback, registered inside the central transaction, ran.
static AFTER_COMMIT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// What the helpers report in `team`'s scope: outside a transaction, in the tenant's own, and
/// in a central transaction around the scope that then rolls back. Returns whether the tenant
/// saw itself in a transaction inside the central one, whether it observed one there, and
/// whether its write survived the central rollback, and whether its `db::after_commit` callback
/// ran anyway.
async fn helpers(team: &Team) -> (bool, bool, bool, bool) {
    tenancy::run(team, async {
        execute("CREATE TABLE notes (id BIGINT PRIMARY KEY)").await;
        assert!(!db::in_transaction().unwrap());
        assert!(db::observe_transaction().is_none());

        let observer = db::transaction(async |tx: &mut Transaction<'_>| {
            assert!(db::in_transaction().unwrap());
            tx.query(support::q("INSERT INTO notes (id) VALUES (1)"))
                .statement()
                .await?;
            Ok::<_, laravel::Error>(db::observe_transaction().expect("an observer"))
        })
        .await
        .unwrap();
        assert_eq!(observer.wait().await, TransactionOutcome::Committed);
    })
    .await
    .unwrap();

    let central = laravel::db::connection(support::CENTRAL).unwrap();
    let (joined, observed) = central
        .transaction(async |_tx: &mut Transaction<'_>| {
            let seen = tenancy::run(team, async {
                let joined = db::in_transaction().unwrap();
                let observed = db::observe_transaction().is_some();
                execute("INSERT INTO notes (id) VALUES (2)").await;
                let key = team.0.clone();
                db::after_commit(move || async move {
                    AFTER_COMMIT.lock().unwrap().push(key);
                    Ok(())
                })
                .await
                .unwrap();
                (joined, observed)
            })
            .await
            .unwrap();
            Err::<(), _>(laravel::Error::msg(format!("{seen:?}")))
        })
        .await
        .map_or_else(
            |error| {
                let seen = error.to_string();
                (seen.starts_with("(true"), seen.ends_with("true)"))
            },
            |()| unreachable!(),
        );
    let survived = tenancy::run(team, count("notes")).await.unwrap() == 2;
    let ran = AFTER_COMMIT.lock().unwrap().contains(&team.0);
    (joined, observed, survived, ran)
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn transaction_helpers_follow_the_tenant_connection_per_tenant_database(_app: Application) {
    let Some(url) = database_url("transaction_helpers_per_tenant_database") else {
        return;
    };
    with_database(&url, &central("db"), async {
        with_keys(
            &url,
            vec![process_key("tx_db_tenant")],
            |teams| async move {
                let (joined, observed, survived, ran) = helpers(&teams[0]).await;
                assert!(
                    !joined,
                    "the tenant's connection isn't in the central transaction"
                );
                assert!(
                    survived,
                    "the tenant's write didn't join the central transaction"
                );
                // The framework's observer and `after_commit` look at any connection: they follow
                // the central transaction, so its rollback drops the tenant's callback even though
                // the tenant's write was kept.
                assert!(observed);
                assert!(!ran);
            },
        )
        .await;
    })
    .await;
}

fn single_app() -> Application {
    app("single", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn transaction_helpers_follow_the_tenant_connection_single_database(_app: Application) {
    let Some(url) = database_url("transaction_helpers_single_database") else {
        return;
    };
    with_database(&url, &central("single"), async {
        let (joined, observed, survived, ran) = helpers(&Team(process_key("tx_single"))).await;
        assert!(joined, "the tenant uses the central connection");
        assert!(observed);
        assert!(
            !survived,
            "the tenant's write rolled back with the central transaction"
        );
        assert!(!ran, "and so did its callback");
    })
    .await;
}

async fn create_widgets(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE widgets (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

fn sqlite_app() -> Application {
    app("sqlite", Mode::Database)
}

#[laravel::test(app = sqlite_app)]
async fn a_held_sqlite_write_transaction_delays_a_tenant_migration(_app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let Some(url) = database_url("a_held_sqlite_write_transaction_delays_a_tenant_migration")
    else {
        return;
    };
    with_database(&url, &central("sqlite"), async {
        with_keys(
            &url,
            vec![process_key("tx_sqlite_tenant")],
            |teams| async move {
                tenancy::run(&teams[0], async {
                    execute("CREATE TABLE notes (id BIGINT PRIMARY KEY)").await;
                    let connection = db::default_connection().unwrap();
                    let migrations = TenantMigrations::new().add(
                        "2026_12_21_000001_create_widgets",
                        tenant_migration!(create_widgets),
                    );

                    let (started, release) = tokio::sync::oneshot::channel::<()>();
                    let holder = connection.transaction(async |tx: &mut Transaction<'_>| {
                        tx.query(support::q("INSERT INTO notes (id) VALUES (1)"))
                            .statement()
                            .await?;
                        let _ = started.send(());
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        Ok::<_, laravel::Error>(())
                    });
                    let migrator = async {
                        release.await.unwrap();
                        let begun = std::time::Instant::now();
                        let ran = migrations.migrate(&connection).await;
                        (ran, begun.elapsed())
                    };
                    let (held, (ran, waited)) = tokio::join!(holder, migrator);
                    held.unwrap();
                    assert_eq!(ran.unwrap(), ["2026_12_21_000001_create_widgets"]);
                    assert!(waited >= Duration::from_millis(200), "waited {waited:?}");
                    assert!(support::table_exists("widgets").await);
                })
                .await
                .unwrap();
            },
        )
        .await;
    })
    .await;
}
