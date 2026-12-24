//! Dropping a tenant database while another role's session is connected (0.1.0-beta.4).
//!
//! PostgreSQL's `DROP DATABASE … WITH (FORCE)` terminates the sessions the dropping role may
//! signal; another role's session (an autovacuum worker, a monitoring tool) fails the drop with
//! "permission denied to terminate process". The package retries with a short backoff. MySQL's
//! `DROP DATABASE` waits for other sessions' locks instead of failing, and SQLite removes the
//! file whoever has it open, so only PostgreSQL retries.
//!
//! This needs a second, non-superuser PostgreSQL role, which the test lets into its databases: set
//! `TENANCY_TEST_POSTGRES_OTHER_ROLE_URL`, such as `postgres://other@127.0.0.1:5432/postgres`.
//! Without it the test is skipped (the default test role can't create one), and fails when
//! `CI=true`. The retry itself is unit-tested in `src/database/postgres.rs` with an injected
//! failure.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::io::Write as _;
use std::time::{Duration, Instant};

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use support::{PREFIX, TestDriver, database_url, driver, process_key, with_database_name};

const OTHER_ROLE: &str = "TENANCY_TEST_POSTGRES_OTHER_ROLE_URL";

fn app() -> Application {
    support::database_app(&support::url_or_unreachable(), |_| {})
}

#[laravel::test(app = app)]
async fn a_drop_waits_out_another_roles_session(_app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = database_url("a_drop_waits_out_another_roles_session") else {
        return;
    };
    let Some(other) = std::env::var(OTHER_ROLE).ok().filter(|url| !url.is_empty()) else {
        assert_ne!(
            std::env::var("CI").as_deref(),
            Ok("true"),
            "{OTHER_ROLE} must be set when CI=true"
        );
        // Written to stderr directly, so the test harness doesn't capture it.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED a_drop_waits_out_another_roles_session: set {OTHER_ROLE}"
        );
        return;
    };
    support::sweep(&url).await;
    let (manager, admin) = support::admin_manager(&url);
    for (database, hold) in [
        // Released after 300 ms: the drop is retried and succeeds.
        (
            format!("{PREFIX}{}", process_key("dropwait")),
            Duration::from_millis(300),
        ),
        // Held for 5 s, longer than the backoff: the drop fails, and the database stays.
        (
            format!("{PREFIX}{}", process_key("dropheld")),
            Duration::from_secs(5),
        ),
    ] {
        manager.create(&database).await.unwrap();
        // A new database is closed to every other role, so this one is let in by name.
        let role = url::Url::parse(&other).unwrap().username().to_owned();
        admin
            .as_ref()
            .expect("PostgreSQL has an admin connection")
            .query(laravel::db::AssertSqlSafe(format!(
                "GRANT CONNECT ON DATABASE \"{database}\" TO \"{role}\""
            )))
            .unprepared()
            .await
            .unwrap();
        let session = laravel::db::manager()
            .connect(ConnectionConfig::new(with_database_name(&other, &database)))
            .unwrap();
        session.query("SELECT 1").scalar::<i32>().await.unwrap();
        let held = tokio::spawn(async move {
            tokio::time::sleep(hold).await;
            session.close().await;
        });

        let started = Instant::now();
        let dropped = manager.drop(&database).await;
        if hold < Duration::from_secs(1) {
            dropped.unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(100),
                "no retry happened"
            );
            assert!(!manager.exists(&database).await.unwrap());
        } else {
            assert!(dropped.is_err(), "the retries aren't bounded");
            assert!(manager.exists(&database).await.unwrap());
            held.await.unwrap();
            manager.drop(&database).await.unwrap();
        }
    }
    if let Some(admin) = admin {
        admin.close().await;
    }
}
