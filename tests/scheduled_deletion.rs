//! Scheduled deletion: a tenant is deleted only once its grace period has passed, by
//! `tenants:delete-due`, which drops its database (database per tenant) and calls the
//! application's handler; a cancelled or rescheduled deletion is left alone, a claimed one can't
//! be cancelled, a failed one is retried, and every function refuses to run inside a tenant
//! scope. In both modes, on the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::foundation::ApplicationBuilder;
use laravel::testing::MakesConsoleRequests as _;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager as _};
use laravel_rust_tenancy::deletion::{self, TenantDeletions};
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenancyConfig, TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_name, database_url, driver,
    process_key, url_or_unreachable, with_database, with_database_name,
};

/// The tenants' rows: a tenant exists while its key is here. The handler removes it.
static ROWS: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);
/// Keys the handler fails for, once each.
static FAIL: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);
/// Every key the handler was called with, in order.
static HANDLED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn rows() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn key(label: &str, mode: &str) -> String {
    format!("del{label}{mode}_{}", std::process::id())
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("deletion_{label}")))
}

fn builder(
    label: &'static str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> ApplicationBuilder {
    builder_on(&url_or_unreachable(), label, configure)
}

fn builder_on(
    url: &str,
    label: &'static str,
    configure: impl FnOnce(&mut TenancyConfig) + 'static,
) -> ApplicationBuilder {
    let url = url.to_owned();
    database_builder_on(&url, &with_database_name(&url, &central(label)), configure)
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            (
                "APP_KEY",
                "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            ),
        ]))
        .with_migrations(deletion::migrations())
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(rows().contains(key.as_str()).then(|| Team(key.into())))
            })));
            app.instance(TenantDeletions::new(|key: TenantKey| async move {
                // It runs centrally, never inside a tenant scope.
                assert_eq!(tenancy::current_key(), None);
                // The race tenants are slow to delete: while one run is still on its first, the other
                // claims the rest, which the first had read as due too.
                if key.as_str().starts_with("delrace") {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                // The account tenant's handler is called only once its database account is gone.
                if key.as_str().contains("acct") {
                    assert_eq!(
                        stored_user(key.as_str()).await,
                        None,
                        "the handler was called while the tenant's account was left"
                    );
                }
                HANDLED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(key.to_string());
                if FAIL
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(key.as_str())
                {
                    return Err(laravel::Error::msg("the handler failed on purpose"));
                }
                rows().remove(key.as_str());
                Ok(())
            }));
        })
}

fn app(mode: Mode, label: &'static str) -> Application {
    builder(label, move |config| config.mode = mode).create()
}

fn database_app() -> Application {
    app(Mode::Database, "db")
}

fn single_app() -> Application {
    app(Mode::SingleDatabase, "single")
}

/// How many times the handler ran for `key`. Keys are unique to each test, which run at once.
fn times_handled(key: &str) -> usize {
    HANDLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|handled| *handled == key)
        .count()
}

/// Whether `key`'s tenant database exists, or `None` in single-database mode.
async fn database_exists(mode: Mode, key: &str) -> Option<bool> {
    if mode != Mode::Database {
        return None;
    }
    let manager = AnyDatabaseManager::from_config().expect("the test application's manager");
    let config = laravel::config();
    let name = database_name(config.section::<TenancyConfig>(), key);
    Some(manager.exists(&name).await.expect("checking the database"))
}

fn status(error: &laravel::Error) -> Option<String> {
    error.downcast_ref::<TenancyError>().map(|error| {
        format!("{error:?}")
            .split([' ', '{', '('])
            .next()
            .unwrap()
            .to_owned()
    })
}

/// Refused inside any tenant scope, and for a tenant the directory doesn't know.
async fn refused(tenants: &Tenants, tag: &str, later: &str, kept: &str) {
    // Refused inside any tenant scope, including the tenant's own.
    for target in [later, kept] {
        let refused = tenancy::run(&Team(kept.to_owned()), async {
            deletion::schedule(tenants, target, Duration::ZERO).await
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(status(&refused).as_deref(), Some("DeletionInTenantScope"));
        assert_eq!(refused.status(), 500);
    }
    let refused = tenancy::run(&Team(kept.to_owned()), async {
        deletion::cancel(later).await
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(status(&refused).as_deref(), Some("DeletionInTenantScope"));
    let refused = tenancy::run(&Team(kept.to_owned()), async {
        deletion::delete_due(
            tenants,
            &laravel::resolve::<TenantDeletions>().await.unwrap(),
        )
        .await
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(status(&refused).as_deref(), Some("DeletionInTenantScope"));

    // An unknown tenant, or an invalid key, can't be scheduled.
    let unknown = deletion::schedule(tenants, &key("nobody", tag), Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(status(&unknown).as_deref(), Some("NoSuchTenant"));
    assert!(
        deletion::schedule(tenants, "Not A Key", Duration::ZERO)
            .await
            .is_err()
    );
}

async fn two_runs_at_once(tenants: &Tenants, tag: &str) {
    // Two runs at once, both reading the same due tenants before either claims them: the
    // compare-and-set on the claim lets one run delete each tenant, never both.
    let raced: Vec<String> = (0..4).map(|n| key(&format!("race{n}"), tag)).collect();
    rows().extend(raced.iter().cloned());
    for key in &raced {
        deletion::schedule(tenants, key, Duration::ZERO)
            .await
            .unwrap();
    }
    let deletions = laravel::resolve::<TenantDeletions>().await.unwrap();
    let (first, second) = tokio::join!(
        deletion::delete_due(tenants, &deletions),
        deletion::delete_due(tenants, &deletions),
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(first.failed.is_empty() && second.failed.is_empty());
    for key in &raced {
        assert_eq!(
            times_handled(key),
            1,
            "{key} was deleted by exactly one run"
        );
        assert!(!rows().contains(key));
    }
    assert_eq!(first.deleted.len() + second.deleted.len(), raced.len());
}

/// A deletion moved later waits again; once its new time has passed, it's deleted.
async fn rescheduled_then_due(app: &Application, tenants: &Tenants, mode: Mode, later: &str) {
    let thirty_days = Duration::from_hours(30 * 24);
    // Thirty days on, `later` is due. Rescheduled further first, it waits again.
    deletion::schedule(tenants, later, thirty_days * 2)
        .await
        .unwrap();
    app.travel(31.days());
    app.command("tenants:delete-due").await.assert_successful();
    assert!(rows().contains(later), "rescheduled to sixty days");
    app.travel(30.days());
    app.command("tenants:delete-due").await.assert_successful();
    assert!(!rows().contains(later));
    assert_ne!(database_exists(mode, later).await, Some(true));
    app.travel_back();
}

/// A dry run lists the due tenants and deletes nothing.
async fn dry_run(app: &Application, mode: Mode, now: &str, failing: &str, later: &str) {
    app.command("tenants:delete-due --dry-run")
        .await
        .assert_successful()
        .assert_output_contains(now)
        .assert_output_contains(failing)
        .assert_output_missing(later);
    assert_eq!(times_handled(now) + times_handled(failing), 0);
    assert_ne!(database_exists(mode, now).await, Some(false));
}

async fn scheduled_deletion(app: &Application, mode: Mode, tag: &str) {
    let tenants = laravel::resolve::<Tenants>().await.unwrap();
    let (later, now, kept, failing) = (
        key("later", tag),
        key("now", tag),
        key("kept", tag),
        key("fail", tag),
    );
    rows().extend([later.clone(), now.clone(), kept.clone(), failing.clone()]);

    refused(&tenants, tag, &later, &kept).await;

    // Thirty days of grace for one, none for two.
    let thirty_days = Duration::from_hours(30 * 24);
    let scheduled = deletion::schedule(&tenants, &later, thirty_days)
        .await
        .unwrap();
    assert!(scheduled.delete_after > laravel::now().timestamp());
    deletion::schedule(&tenants, &now, Duration::ZERO)
        .await
        .unwrap();
    deletion::schedule(&tenants, &failing, Duration::ZERO)
        .await
        .unwrap();
    app.command(&format!(
        "tenants:schedule-deletion --tenant={kept} --days=1"
    ))
    .await
    .assert_successful();
    assert!(deletion::cancel(&kept).await.unwrap(), "it was scheduled");
    assert!(
        !deletion::cancel(&kept).await.unwrap(),
        "nothing left to cancel"
    );
    assert_eq!(deletion::scheduled(&kept).await.unwrap(), None);
    assert_eq!(
        deletion::all()
            .await
            .unwrap()
            .into_iter()
            .map(|deletion| deletion.key.to_string())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([later.clone(), now.clone(), failing.clone()])
    );

    dry_run(app, mode, &now, &failing, &later).await;

    // The run: `now` is deleted; `failing`'s handler fails, so its run exits 1 and it stays
    // claimed, its database already dropped; `later` and `kept` are untouched.
    FAIL.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(failing.clone());
    app.command("tenants:delete-due")
        .await
        .assert_exit_code(1)
        .assert_output_contains(&format!("Deleted tenant `{now}`"))
        .assert_error_output_contains(&failing);
    assert!(!rows().contains(&now));
    assert_eq!(deletion::scheduled(&now).await.unwrap(), None);
    assert!(rows().contains(&failing));
    let claimed = deletion::scheduled(&failing).await.unwrap().unwrap();
    assert!(
        claimed.started_at.is_some(),
        "a failed deletion stays claimed"
    );
    for gone in [&now, &failing] {
        assert_ne!(database_exists(mode, gone).await, Some(true), "{gone}");
    }
    for kept in [&later, &kept] {
        assert!(rows().contains(kept.as_str()));
        assert_ne!(database_exists(mode, kept).await, Some(false), "{kept}");
    }

    // A claimed deletion can't be cancelled or rescheduled, and isn't tried again until its
    // claim is stale.
    let refused = deletion::cancel(&failing).await.unwrap_err();
    assert_eq!(status(&refused).as_deref(), Some("DeletionInProgress"));
    assert_eq!(refused.status(), 409);
    let refused = deletion::schedule(&tenants, &failing, thirty_days)
        .await
        .unwrap_err();
    assert_eq!(status(&refused).as_deref(), Some("DeletionInProgress"));
    let before = times_handled(&failing);
    app.command("tenants:delete-due").await.assert_successful();
    assert_eq!(
        times_handled(&failing),
        before,
        "a live claim is left alone"
    );

    // After the claim timeout, the next run deletes it from the start.
    app.travel(16.minutes());
    app.command("tenants:delete-due")
        .await
        .assert_successful()
        .assert_output_contains(&format!("Deleted tenant `{failing}`"));
    assert!(!rows().contains(&failing));
    assert_eq!(deletion::scheduled(&failing).await.unwrap(), None);

    rescheduled_then_due(app, &tenants, mode, &later).await;

    two_runs_at_once(&tenants, tag).await;

    // The handler ran once per attempt, centrally, and for nothing that wasn't due.
    assert_eq!(times_handled(&kept), 0);
    assert_eq!(times_handled(&failing), 2);
    assert_eq!(times_handled(&now), 1);
    assert_eq!(times_handled(&later), 1);
    rows().remove(&kept);
}

#[laravel::test(app = database_app)]
async fn scheduled_deletion_in_database_per_tenant_mode(app: Application) {
    let Some(url) = database_url("scheduled_deletion_in_database_per_tenant_mode") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        let keys = ["later", "now", "kept", "fail"]
            .iter()
            .map(|label| key(label, "d"))
            .collect();
        support::with_keys(&url, keys, |_| async {
            scheduled_deletion(&app, Mode::Database, "d").await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn scheduled_deletion_in_single_database_mode(app: Application) {
    let Some(url) = database_url("scheduled_deletion_in_single_database_mode") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        scheduled_deletion(&app, Mode::SingleDatabase, "s").await;
    })
    .await;
}

fn app_without_handler() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &url, |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|_key: TenantKey| async move {
                Ok(None::<Team>)
            })));
        })
        .create()
}

/// `tenants:delete-due` without a registered handler deletes nothing and says why, before it
/// reads anything.
#[laravel::test(app = app_without_handler)]
async fn delete_due_needs_a_handler(app: Application) {
    app.command("tenants:delete-due")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("No `TenantDeletions` handler is registered");
}

fn accounts_app() -> Application {
    builder("acct", |config| {
        config.mysql_tenant_users = driver() == TestDriver::MySql;
        config.mysql_tenant_user_prefix = format!("{PREFIX}u");
        config.mysql_tenant_user_host = "%".into();
    })
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .create()
}

/// The PostgreSQL server whose admin role may create roles (`TENANCY_TEST_ROLES_URL`), on the
/// PostgreSQL driver; required on CI.
fn roles_url() -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var("TENANCY_TEST_ROLES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("TENANCY_TEST_ROLES_URL must be set when CI=true")
        }
        _ => None,
    }
}

fn roles_accounts_app() -> Application {
    let url = roles_url();
    let on = url.is_some();
    builder_on(
        &url.unwrap_or_else(support::unreachable_url),
        "pgacct",
        move |config| {
            config.tenant_database_users = on;
            config.mysql_tenant_user_prefix = format!("{PREFIX}u");
        },
    )
    .with_migrations(laravel_rust_tenancy::mysql_users::migrations())
    .create()
}

/// `n`th bind placeholder in the driver's syntax.
fn placeholder(n: usize) -> String {
    if driver() == TestDriver::Postgres {
        format!("${n}")
    } else {
        "?".to_owned()
    }
}

async fn stored_user(key: &str) -> Option<String> {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(format!(
            "SELECT username FROM tenant_database_users WHERE tenant_key = {}",
            placeholder(1)
        )))
        .bind(key.to_owned())
        .scalar::<String>()
        .await
        .unwrap()
}

/// How a test stops the tenant's account from being dropped, and lets it be dropped again.
#[derive(Clone, Copy)]
enum Stub {
    /// MySQL: point the package's record of the account at a name it wouldn't make, which is
    /// never put in SQL, so the drop fails while the real account stays on the server.
    MySqlName,
    /// PostgreSQL: grant the tenant's login role a privilege on a central table, so the server
    /// refuses `DROP ROLE` while the privilege is there.
    PostgresGrant,
}

impl Stub {
    async fn central(sql: String, binds: &[&str]) {
        let connection = laravel::db::connection(support::CENTRAL).unwrap();
        let mut query = connection.query(AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind((*bind).to_owned());
        }
        query.statement().await.unwrap();
    }

    async fn block(self, key: &str, user: &str) {
        match self {
            Self::MySqlName => {
                Self::central(
                    "UPDATE tenant_database_users SET username = ? WHERE tenant_key = ?".into(),
                    &[&format!("{user}'x"), key],
                )
                .await;
            }
            Self::PostgresGrant => {
                Self::central(
                    format!("GRANT SELECT ON tenant_deletions TO \"{user}\""),
                    &[],
                )
                .await;
            }
        }
    }

    async fn unblock(self, key: &str, user: &str) {
        match self {
            Self::MySqlName => {
                Self::central(
                    "UPDATE tenant_database_users SET username = ? WHERE tenant_key = ?".into(),
                    &[user, key],
                )
                .await;
            }
            Self::PostgresGrant => {
                Self::central(
                    format!("REVOKE SELECT ON tenant_deletions FROM \"{user}\""),
                    &[],
                )
                .await;
            }
        }
    }

    async fn account_exists(self, user: &str) -> bool {
        let admin = laravel::db::connection(support::CENTRAL).unwrap();
        match self {
            Self::MySqlName => support::leftover_mysql_users(&admin)
                .await
                .iter()
                .any(|(name, _)| name == user),
            Self::PostgresGrant => admin
                .query("SELECT rolname::text FROM pg_roles WHERE rolname = $1")
                .bind(user.to_owned())
                .scalar::<String>()
                .await
                .unwrap()
                .is_some(),
        }
    }
}

/// The deletion's claim time, which a retry moves.
async fn claimed_at(key: &str) -> laravel::time::Timestamp {
    deletion::scheduled(key)
        .await
        .unwrap()
        .expect("the deletion is still recorded")
        .started_at
        .expect("the deletion stays claimed")
}

/// A tenant whose database account can't be dropped: its database goes, but the deletion stays
/// claimed, the run reports the failure and exits `1`, a retry after the claim timeout fails the
/// same way while the account is still there, and the handler that deletes the tenant's row is
/// called only once the account is gone.
async fn undroppable_account(app: &Application, url: &str, label: &'static str, stub: Stub) {
    with_database(url, &central(label), async {
        app.command("migrate").await.assert_successful();
        let key = key(label, "d");
        support::with_cleanup(url, std::slice::from_ref(&key), async {
            let tenants = laravel::resolve::<Tenants>().await.unwrap();
            rows().insert(key.clone());
            tenants.provision(&Team(key.clone())).await.unwrap();
            let user = stored_user(&key).await.expect("a per-tenant account");
            assert!(stub.account_exists(&user).await);
            stub.block(&key, &user).await;
            deletion::schedule(&tenants, &key, Duration::ZERO)
                .await
                .unwrap();

            // The run: the database is dropped, the account isn't, so the run reports it and
            // exits 1, and the handler isn't called.
            app.command("tenants:delete-due")
                .await
                .assert_exit_code(1)
                .assert_error_output_contains(&key)
                .assert_error_output_contains("its database account wasn't")
                .assert_output_missing("Deleted tenant");
            assert_eq!(times_handled(&key), 0, "the handler waits for the account");
            assert!(rows().contains(&key));
            assert_eq!(database_exists(Mode::Database, &key).await, Some(false));
            assert!(stub.account_exists(&user).await);
            let first = claimed_at(&key).await;

            // Claimed: left alone by the next run, and not cancellable.
            app.command("tenants:delete-due").await.assert_successful();
            assert_eq!(claimed_at(&key).await, first);
            let refused = deletion::cancel(&key).await.unwrap_err();
            assert_eq!(status(&refused).as_deref(), Some("DeletionInProgress"));

            // After the claim timeout it's retried, and fails the same way while the account
            // can't be dropped.
            app.travel(16.minutes());
            app.command("tenants:delete-due")
                .await
                .assert_exit_code(1)
                .assert_error_output_contains(&key);
            assert!(claimed_at(&key).await > first, "claimed again by the retry");
            assert_eq!(times_handled(&key), 0, "the handler still waits");
            assert!(rows().contains(&key));
            assert!(stub.account_exists(&user).await);

            // Repaired: the next retry drops the account, and only then calls the handler.
            stub.unblock(&key, &user).await;
            app.travel(16.minutes());
            app.command("tenants:delete-due")
                .await
                .assert_successful()
                .assert_output_contains(&format!("Deleted tenant `{key}`"));
            assert!(!stub.account_exists(&user).await);
            assert_eq!(stored_user(&key).await, None);
            assert_eq!(times_handled(&key), 1);
            assert!(!rows().contains(&key));
            assert_eq!(deletion::scheduled(&key).await.unwrap(), None);
            app.travel_back();
        })
        .await;
    })
    .await;
}

/// MySQL, per-tenant users.
#[laravel::test(app = accounts_app)]
async fn an_account_that_cannot_be_dropped_holds_back_the_handler(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("an_account_that_cannot_be_dropped_holds_back_the_handler") else {
        return;
    };
    undroppable_account(&app, &url, "acct", Stub::MySqlName).await;
}

/// PostgreSQL, a role per tenant, on the server whose admin may create roles.
#[laravel::test(app = roles_accounts_app)]
async fn a_role_that_cannot_be_dropped_holds_back_the_handler(app: Application) {
    let Some(url) = roles_url() else {
        return;
    };
    undroppable_account(&app, &url, "pgacct", Stub::PostgresGrant).await;
}
