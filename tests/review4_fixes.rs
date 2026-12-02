//! Tests for the fixes to REVIEW-4's findings and unverified suspicions, beyond the review's own
//! `tests/review4.rs`. Run on each driver with `TENANCY_TEST_DRIVER` (see `tests/support/mod.rs`).

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, url_or_unreachable,
};

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn tenants() -> Tenants {
    Tenants::new(find_with(|key: TenantKey| async move {
        Ok(Some(Team(key.into())))
    }))
}

// ---------------------------------------------------------------------------------------------
// R4-9 and suspicion 8: the central SQLite file reached through a symlink with another stem.
// ---------------------------------------------------------------------------------------------

fn linked_key() -> String {
    process_key("r4link_central")
}

fn linked_central() -> std::path::PathBuf {
    support::sqlite_dir().join(format!("central_link_{}.sqlite", std::process::id()))
}

fn linked_central_app() -> Application {
    let url = url_or_unreachable();
    let central = if driver() == TestDriver::Sqlite {
        // The central URL is a symlink, with another stem, to the tenant's file (made by the
        // test, after the suite's sweep).
        let tenant = support::sqlite_dir().join(format!("{PREFIX}{}.sqlite", linked_key()));
        let link = linked_central();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&tenant, &link).unwrap();
        format!("sqlite://{}?mode=rwc", link.display())
    } else {
        url.clone()
    };
    database_builder_on(&url, &central, |_| {})
        .with_services(|app| {
            app.instance(tenants());
        })
        .create()
}

/// The central file, reached through a symlink whose name has another stem, is still the
/// central file: the tenant whose file it is can't be entered, provisioned or dropped.
#[laravel::test(app = linked_central_app)]
async fn sqlite_central_file_through_a_symlink_is_protected(_app: Application) {
    if driver() != TestDriver::Sqlite {
        return;
    }
    let key = linked_key();
    support::sweep(&url_or_unreachable()).await;
    let tenant = support::sqlite_dir().join(format!("{PREFIX}{key}.sqlite"));
    std::fs::write(&tenant, b"").unwrap();
    let entered = tenancy::run(&Team(key.clone()), async {}).await;
    assert!(
        entered
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::TenantIsCentral { .. }
            ))),
        "{entered:?}"
    );
    let provisioned = tenants().provision(&Team(key.clone())).await;
    assert!(
        provisioned
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::ProtectedDatabase { .. }
            ))),
        "{provisioned:?}"
    );
    let deprovisioned = tenants().deprovision(&Team(key)).await;
    assert!(deprovisioned.is_err(), "{deprovisioned:?}");
    assert!(tenant.exists(), "the central file was dropped");
    laravel::db::manager().disconnect(support::CENTRAL);
    let _ = std::fs::remove_file(linked_central());
    let _ = std::fs::remove_file(tenant);
}

// ---------------------------------------------------------------------------------------------
// R4-11: readiness is checked again on an interval, and the marker carries an identity.
// ---------------------------------------------------------------------------------------------

fn no_interval_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.readiness_revalidate_interval = std::time::Duration::ZERO;
    })
    .with_services(|app| {
        app.instance(tenants());
    })
    .create()
}

fn tenant_database(key: &str) -> String {
    let config = laravel::config();
    support::database_name(config.section::<laravel_rust_tenancy::TenancyConfig>(), key)
}

async fn first_note() -> laravel::Result<Option<String>> {
    laravel::db::default_connection()?
        .query("SELECT body FROM notes WHERE id = 1")
        .scalar::<String>()
        .await
}

/// With no interval, the first entry after another process dropped and recreated the database
/// is refused, on every driver.
#[laravel::test(app = no_interval_app)]
async fn r4_11_with_no_interval(_app: Application) {
    let Some(url) = support::database_url("r4_11_with_no_interval") else {
        return;
    };
    let admin_url = url.clone();
    support::with_tenants(&url, &["r4now"], |teams| async move {
        let team = teams[0].clone();
        Box::pin(tenancy::run(&team, async {
            support::execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
                .await;
        }))
        .await
        .unwrap();
        let database = tenant_database(&team.0);
        let (other, admin) = support::admin_manager(&admin_url);
        other.drop(&database).await.unwrap();
        other.create(&database).await.unwrap();
        if let Some(admin) = admin {
            admin.close().await;
        }
        let entered = Box::pin(tenancy::run(&team, first_note())).await;
        assert!(
            entered
                .as_ref()
                .is_err_and(|error| is(error, |error| matches!(
                    error,
                    TenancyError::TenantNotReady { .. }
                ))),
            "{entered:?}"
        );
    })
    .await;
}

/// Another process drops the tenant's database and provisions a new one under the same key: a
/// new identity. The next check here sees the identity changed, forgets the old connection, and
/// serves the new database, never the old one's rows.
#[laravel::test(app = no_interval_app)]
async fn r4_11_a_reprovisioned_database_is_served_afresh(_app: Application) {
    let Some(url) = support::database_url("r4_11_a_reprovisioned_database_is_served_afresh") else {
        return;
    };
    let admin_url = url.clone();
    support::with_tenants(&url, &["r4again"], |teams| async move {
        let team = teams[0].clone();
        Box::pin(tenancy::run(&team, async {
            support::execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
                .await;
            support::execute("INSERT INTO notes VALUES (1, 'the previous tenant''s')").await;
        }))
        .await
        .unwrap();
        let database = tenant_database(&team.0);
        let (other, admin) = support::admin_manager(&admin_url);
        other.drop(&database).await.unwrap();
        other.create(&database).await.unwrap();
        support::mark_ready(&admin_url, &database).await;
        if let Some(admin) = admin {
            admin.close().await;
        }
        let entered = Box::pin(tenancy::run(&team, first_note())).await.unwrap();
        assert!(
            !matches!(&entered, Ok(Some(body)) if body.starts_with("the previous")),
            "the old database's row was served: {entered:?}"
        );
        assert!(
            entered.is_err(),
            "the new database has no notes table: {entered:?}"
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R4-10 and suspicion 1: tenants from before the marker, and `tenants:mark-ready`.
// ---------------------------------------------------------------------------------------------

async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

async fn create_more(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE more (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Ok(())
}

fn one_migration() -> laravel_rust_tenancy::migrations::TenantMigrations {
    laravel_rust_tenancy::migrations::TenantMigrations::new().add(
        "2026_12_02_000001_create_notes",
        laravel_rust_tenancy::tenant_migration!(create_notes),
    )
}

fn two_migrations() -> laravel_rust_tenancy::migrations::TenantMigrations {
    one_migration().add(
        "2026_12_02_000002_create_more",
        laravel_rust_tenancy::tenant_migration!(create_more),
    )
}

fn upgrade_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(tenants());
            app.instance(one_migration());
        })
        .create()
}

/// A tenant as beta.1 and beta.2 left it: a database migrated with the public migrator, and no
/// marker.
async fn legacy_tenant(url: &str, key: &str) -> String {
    let database = tenant_database(key);
    laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
        .unwrap()
        .create(&database)
        .await
        .unwrap();
    let direct = support::direct_connection(url, &database);
    one_migration().migrate(&direct).await.unwrap();
    direct.close().await;
    database
}

fn not_ready(result: &laravel::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        is(error, |error| {
            matches!(error, TenancyError::TenantNotReady { .. })
        })
    })
}

/// R4-10: with no marker, only a PostgreSQL tenant whose every registered migration is applied
/// is ready; on MySQL and SQLite it never is. `tenants:mark-ready` gives it a marker, after
/// which it's ready on every driver.
#[laravel::test(app = upgrade_app)]
async fn a_tenant_without_a_marker_and_tenants_mark_ready(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;

    let Some(url) = support::database_url("a_tenant_without_a_marker_and_tenants_mark_ready")
    else {
        return;
    };
    let key = support::unique_key("r4legacy");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        legacy_tenant(&url, &key).await;
        let entered = tenancy::run(&Team(key.clone()), async {}).await;
        if driver() == TestDriver::Postgres {
            assert!(entered.is_ok(), "{entered:?}");
        } else {
            assert!(not_ready(&entered), "{entered:?}");
        }

        app.command(&format!("tenants:mark-ready --tenant={key}"))
            .await
            .assert_successful();
        let marker = Box::pin(tenancy::run(&Team(key.clone()), async {
            support::scalar("SELECT status FROM tenant_provisioning WHERE id = 1").await
        }))
        .await;
        assert_eq!(marker.unwrap(), "ready");
    })
    .await;
}

fn pending_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(tenants());
            app.instance(two_migrations());
        })
        .create()
}

/// A PostgreSQL tenant without a marker and with a registered migration not yet applied isn't
/// ready, and `tenants:mark-ready` refuses it; `tenants:migrate` then makes it ready.
#[laravel::test(app = pending_app)]
async fn mark_ready_refuses_a_tenant_with_pending_migrations(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;

    let Some(url) = support::database_url("mark_ready_refuses_a_tenant_with_pending_migrations")
    else {
        return;
    };
    let key = support::unique_key("r4pending");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        legacy_tenant(&url, &key).await;
        assert!(not_ready(&tenancy::run(&Team(key.clone()), async {}).await));
        app.command(&format!("tenants:mark-ready --tenant={key}"))
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("2026_12_02_000002_create_more");
        assert!(not_ready(&tenancy::run(&Team(key.clone()), async {}).await));
        app.command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_successful();
        assert!(tenancy::run(&Team(key.clone()), async {}).await.is_ok());
    })
    .await;
}

/// Suspicion 1: a PostgreSQL tenant from before the marker, ready by the fallback, is never
/// marked `provisioning` by `tenants:migrate`, so other processes never see it become not ready.
/// Every statement the run sends to the tenant's database is recorded and checked.
#[laravel::test(app = upgrade_app)]
async fn a_legacy_tenant_never_becomes_unready_during_tenants_migrate(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;

    let Some(url) =
        support::database_url("a_legacy_tenant_never_becomes_unready_during_tenants_migrate")
    else {
        return;
    };
    if driver() != TestDriver::Postgres {
        return;
    }
    let key = support::unique_key("r4upgrade");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        legacy_tenant(&url, &key).await;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = std::sync::Arc::clone(&seen);
        let connection = format!("tenant_{key}");
        laravel::db::manager().before_executing(move |query| {
            if query.connection == connection {
                record.lock().unwrap().push(query.sql.clone());
            }
            Ok(())
        });
        app.command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_successful();
        let seen = seen.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|sql| sql.contains("'provisioning'")),
            "the run marked the tenant provisioning: {seen:#?}"
        );
        let marker = Box::pin(tenancy::run(&Team(key.clone()), async {
            support::scalar("SELECT status FROM tenant_provisioning WHERE id = 1").await
        }))
        .await;
        assert_eq!(marker.unwrap(), "ready");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R4-14: the generated finder walks keys in byte order, whatever the column's collation.
// ---------------------------------------------------------------------------------------------

#[laravel::model::model]
pub struct Shop {
    pub id: i64,
    pub slug: String,
}

impl laravel_rust_tenancy::Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.slug.clone()
    }
}

laravel_rust_tenancy::tenant_finder!(Shops, Shop, slug);

fn shops_central() -> String {
    format!("{PREFIX}{}", process_key("r4_shops"))
}

fn shops_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &support::with_database_name(&url, &shops_central()),
        |_| {},
    )
    .create()
}

/// A `slug` column in the database's default collation (`en_US.UTF-8` here on PostgreSQL,
/// `utf8mb4_0900_ai_ci` on MySQL), with keys that differ only in `-` and `_`: every chunk size
/// walks all of them once.
#[laravel::test(app = shops_app)]
async fn the_generated_finder_walks_a_linguistic_column_in_byte_order(_app: Application) {
    let Some(url) =
        support::database_url("the_generated_finder_walks_a_linguistic_column_in_byte_order")
    else {
        return;
    };
    support::with_database(&url, &shops_central(), async {
        support::execute("CREATE TABLE shops (id BIGINT PRIMARY KEY, slug VARCHAR(64) NOT NULL)")
            .await;
        support::execute(
            "INSERT INTO shops VALUES (1, 'r4ord-x'), (2, 'r4ord_x'), (3, 'r4ordax'), (4, 'r4ord-y')",
        )
        .await;
        for size in [1, 2, 3, 100] {
            let tenants = Tenants::new(Shops);
            let mut walk = tenants.walk(std::num::NonZeroUsize::new(size).unwrap());
            let mut keys = Vec::new();
            while let Some(chunk) = walk.next_chunk().await.unwrap() {
                keys.extend(chunk.iter().map(|tenant| tenant.key().to_string()));
            }
            assert_eq!(
                keys,
                ["r4ord-x", "r4ord-y", "r4ord_x", "r4ordax"],
                "chunks of {size}"
            );
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// R4-15: empty hosts and central domains are never a tenant's.
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "default-tenant")]
mod domains {
    use laravel::testing::MakesConsoleRequests as _;
    use laravel_rust_tenancy::default_tenant::{self, TenantDomain, TenantRecord, TenantRecords};

    use super::*;

    fn central() -> String {
        format!("{PREFIX}{}", process_key("r4_fix_domains"))
    }

    fn app() -> Application {
        let url = url_or_unreachable();
        database_builder_on(
            &url,
            &support::with_database_name(&url, &central()),
            |config| {
                config.mode = laravel_rust_tenancy::Mode::SingleDatabase;
                config.central_domains = vec!["app.example.test".into()];
            },
        )
        .with_migrations(default_tenant::migrations())
        .with_migrations(default_tenant::domain_migrations())
        .with_services(|app| {
            app.instance(Tenants::new(TenantRecords));
        })
        .create()
    }

    #[laravel::test(app = app)]
    async fn empty_hosts_and_central_domains_are_refused(app: Application) {
        let Some(url) = support::database_url("empty_hosts_and_central_domains_are_refused") else {
            return;
        };
        support::with_database(&url, &central(), async {
            app.command("migrate").await.assert_successful();
            TenantRecord::register("r4host", "Host").await.unwrap();
            for host in ["", ":443", ".", "APP.example.test.", "app.example.test:8080"] {
                let attached = TenantDomain::attach(host, "r4host").await;
                assert!(
                    attached.as_ref().is_err_and(|error| is(error, |error| matches!(
                        error,
                        TenancyError::DomainNotAllowed { .. }
                    ))),
                    "{host:?}: {:?}",
                    attached.map(|domain| domain.domain)
                );
            }
            // Even a row written around `attach` doesn't resolve.
            laravel::db::default_connection()
                .unwrap()
                .query(
                    "INSERT INTO tenant_domains (domain, tenant_key) VALUES ('app.example.test', 'r4host')",
                )
                .statement()
                .await
                .unwrap();
            assert_eq!(
                default_tenant::find_domain("app.example.test".into())
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(default_tenant::find_domain(String::new()).await.unwrap(), None);
        })
        .await;
    }
}

// ---------------------------------------------------------------------------------------------
// Reserved tenant keys.
// ---------------------------------------------------------------------------------------------

fn reserved_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.reserved_keys.push("billing".into());
    })
    .with_services(|app| {
        app.instance(tenants());
    })
    .create()
}

/// A reserved key never resolves, can't be entered, and can't be provisioned; the defaults
/// include `www`, and the application can add its own.
#[laravel::test(app = reserved_app)]
async fn reserved_keys_are_never_tenants(_app: Application) {
    let reserved = |result: &laravel::Result<()>| {
        result.as_ref().is_err_and(|error| {
            is(error, |error| {
                matches!(error, TenancyError::ReservedKey { .. })
            })
        })
    };
    for key in ["www", "admin", "central", "billing"] {
        assert!(
            TenantKey::parse(key).is_err_and(|error| error.status().as_u16() == 404),
            "{key}"
        );
        assert!(
            reserved(&tenancy::run(&Team(key.into()), async {}).await),
            "{key}"
        );
        let provisioned = tenants().provision(&Team(key.into())).await.map(drop);
        assert!(reserved(&provisioned), "{key}: {provisioned:?}");
    }
    assert!(TenantKey::parse("wwww").is_ok());
}

// ---------------------------------------------------------------------------------------------
// Tenant signed URLs behind a proxy that terminates TLS, as Laravel Herd's `herd secure` does.
// ---------------------------------------------------------------------------------------------

mod behind_a_proxy {
    use laravel::config::Env;
    use laravel::routing::Router;
    use laravel::testing::MakesHttpRequests as _;
    use laravel_rust_tenancy::middleware::InitializeTenancy;
    use laravel_rust_tenancy::resolvers::SubdomainResolver;
    use laravel_rust_tenancy::signed::{self, ValidateTenantSignature};

    use super::*;

    const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    async fn shared() -> laravel::Result<String> {
        Ok(format!("shared by {}", tenancy::require_key()?))
    }

    fn app(trust_local_proxy: bool) -> Application {
        support::database_builder(&support::unreachable_url(), |config| {
            config.mode = laravel_rust_tenancy::Mode::SingleDatabase;
            config.central_domains = vec!["saas.test".into()];
        })
        .replace_env(Env::from_iter([
            ("APP_ENV", "local"),
            ("APP_URL", "https://saas.test"),
            ("APP_KEY", APP_KEY),
        ]))
        .with_middleware(move |middleware, _config| {
            if trust_local_proxy {
                middleware.trust_proxies(["127.0.0.1"]);
            }
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(
                        SubdomainResolver::new(),
                        find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) }),
                    ))
                    .group(|route| {
                        route.get("/share", || async {
                            signed::signed_route(shared, Vec::<(&str, &str)>::new())
                        });
                        route.middleware(ValidateTenantSignature).group(|route| {
                            route.get("/shared", shared);
                        });
                    });
            });
        })
        .create()
    }

    fn untrusting_app() -> Application {
        app(false)
    }

    fn trusting_app() -> Application {
        app(true)
    }

    /// The path and query of a signed URL, and its origin.
    fn split(url: &str) -> (&str, &str) {
        let at = url.find("/shared").expect("a /shared URL");
        (&url[..at], &url[at..])
    }

    /// What the proxy sends the app for a browser request to `https://acme.saas.test{path}`:
    /// plain HTTP from 127.0.0.1, with the `Host` and `X-Forwarded-Proto: https`.
    async fn through_the_proxy(app: &Application, path: &str) -> laravel::testing::TestResponse {
        app.get(format!("http://acme.saas.test{path}"))
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-host", "acme.saas.test")
            .await
    }

    /// The proxy isn't trusted (no `trust_proxies`): the framework drops its `X-Forwarded-*`
    /// headers, so the app sees every request as plain HTTP. A URL it signs in a request says
    /// `http://`, and verifies, because the follow-up request is read the same way. A URL signed
    /// for `https://` (outside a request, or by a process that did trust the proxy) is refused.
    #[laravel::test(app = untrusting_app)]
    async fn an_untrusted_proxy_makes_every_url_http(app: Application) {
        let link = through_the_proxy(&app, "/share").await;
        link.assert_status(200);
        let url = link.text();
        let (origin, path) = split(&url);
        assert_eq!(origin, "http://acme.saas.test");
        through_the_proxy(&app, path)
            .await
            .assert_status(200)
            .assert_see("shared by acme");
    }

    /// Trusting the local proxy (`middleware.trust_proxies(["127.0.0.1"])`, the framework's way)
    /// makes the app see `https`: signed URLs say `https://`, verify through the proxy, and a
    /// copy fetched over plain HTTP (the scheme is signed) is refused.
    #[laravel::test(app = trusting_app)]
    async fn a_trusted_proxy_signs_and_verifies_https(app: Application) {
        let link = through_the_proxy(&app, "/share").await;
        link.assert_status(200);
        let url = link.text();
        let (origin, path) = split(&url);
        assert_eq!(origin, "https://acme.saas.test");
        through_the_proxy(&app, path)
            .await
            .assert_status(200)
            .assert_see("shared by acme");
        app.get(format!("http://acme.saas.test{path}"))
            .await
            .assert_status(403);
    }
}

// ---------------------------------------------------------------------------------------------
// REVIEW-4's unverified suspicions.
// ---------------------------------------------------------------------------------------------

async fn fails_part_way(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q("CREATE TABLE half_done (id BIGINT PRIMARY KEY)"))
        .statement()
        .await?;
    Err(laravel::Error::msg(
        "the migration fails part-way on purpose",
    ))
}

fn failing_later_app() -> Application {
    support::database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(tenants());
            app.instance(one_migration().add(
                "2026_12_02_000003_fails_part_way",
                laravel_rust_tenancy::tenant_migration!(fails_part_way),
            ));
        })
        .create()
}

/// Suspicion 4: a ready tenant whose later migration fails part-way. By design it stays ready
/// and is served (provisioning never makes a ready tenant unready); `tenants:migrate` reports the
/// failure, and on MySQL, where the half-done table stays, `status` says partially applied.
/// `tenants:mark-ready` refuses to vouch for it.
#[laravel::test(app = failing_later_app)]
async fn a_ready_tenant_whose_later_migration_fails_stays_ready(app: Application) {
    use laravel::testing::MakesConsoleRequests as _;

    let Some(url) = support::database_url("a_ready_tenant_whose_later_migration_fails_stays_ready")
    else {
        return;
    };
    let key = support::unique_key("r4later");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        // Ready with the first migration only, as before a deploy that added the second.
        legacy_tenant(&url, &key).await;
        support::mark_ready(&url, &tenant_database(&key)).await;
        assert!(tenancy::run(&Team(key.clone()), async {}).await.is_ok());

        app.command(&format!("tenants:migrate --tenant={key}"))
            .await
            .assert_exit_code(1);
        assert!(
            tenancy::run(&Team(key.clone()), async {}).await.is_ok(),
            "a ready tenant became unready"
        );
        let partial = Box::pin(tenancy::run(
            &Team(key.clone()),
            support::partially_applied(),
        ))
        .await
        .unwrap();
        if driver() == TestDriver::MySql {
            assert_eq!(partial, ["2026_12_02_000003_fails_part_way"]);
        } else {
            assert!(partial.is_empty(), "{partial:?}");
        }
        app.command(&format!("tenants:mark-ready --tenant={key}"))
            .await
            .assert_exit_code(1);
    })
    .await;
}

/// Suspicion 7: the configured SQLite directory is a symlink, repointed while the process runs.
/// The first directory it resolved to is kept; the next use refuses rather than move tenants.
#[laravel::test]
async fn a_repointed_sqlite_directory_is_refused() {
    use laravel_rust_tenancy::database::SqliteDatabaseManager;

    if driver() != TestDriver::Sqlite {
        return;
    }
    let base = support::sqlite_dir().join(format!("r4_repoint_{}", std::process::id()));
    let (first, second, link) = (base.join("first"), base.join("second"), base.join("link"));
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    SqliteDatabaseManager::new(&link).unwrap();

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    let moved = SqliteDatabaseManager::new(&link);
    assert!(
        moved
            .as_ref()
            .is_err_and(|error| is(error, |error| matches!(
                error,
                TenancyError::SqliteDirectory { .. }
            ))),
        "{moved:?}"
    );
}

fn guard_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &support::with_database_name(&url, &format!("{PREFIX}{}", process_key("r4_fix_guard"))),
        |config| {
            config.mode = laravel_rust_tenancy::Mode::SingleDatabase;
        },
    )
    .create()
}

/// Suspicion 10: the statement that panicked the write guard (R4-6) is now refused with an
/// error, and the connection goes on working for the same tenant.
#[laravel::test(app = guard_app)]
async fn a_refused_statement_leaves_the_connection_working(_app: Application) {
    let Some(url) = support::database_url("a_refused_statement_leaves_the_connection_working")
    else {
        return;
    };
    let central = format!("{PREFIX}{}", process_key("r4_fix_guard"));
    support::with_database(&url, &central, async {
        let team = Team("tenant_a".into());
        let run = |sql: &'static str| {
            let team = team.clone();
            async move {
                Box::pin(tenancy::run(&team, async move {
                    laravel::db::default_connection()?
                        .query(sql)
                        .statement()
                        .await
                        .map(drop)
                }))
                .await
            }
        };
        for _ in 0..3 {
            let refused =
                run("UPDATE posts SET ann\u{e9}e = 2026 WHERE posts.tenant_id = 'tenant_a'")
                    .await
                    .unwrap();
            assert!(refused.is_err());
            run("SELECT 1").await.unwrap().unwrap();
        }
    })
    .await;
}

fn readiness_only_app() -> Application {
    support::database_builder(&url_or_unreachable(), |config| {
        config.verify_tenant_database = false;
    })
    .create()
}

/// Suspicion 12: turning the identity check off (`verify_tenant_database = false`) no longer
/// turns the readiness check off: a database that isn't provisioned is still refused.
#[laravel::test(app = readiness_only_app)]
async fn turning_off_the_identity_check_keeps_the_readiness_check(_app: Application) {
    let Some(url) =
        support::database_url("turning_off_the_identity_check_keeps_the_readiness_check")
    else {
        return;
    };
    let key = support::unique_key("r4identity");
    support::with_cleanup(&url, std::slice::from_ref(&key), async {
        assert!(not_ready(&tenancy::run(&Team(key.clone()), async {}).await));
        laravel_rust_tenancy::database::AnyDatabaseManager::from_config()
            .unwrap()
            .create(&tenant_database(&key))
            .await
            .unwrap();
        assert!(not_ready(&tenancy::run(&Team(key.clone()), async {}).await));
        support::mark_ready(&url, &tenant_database(&key)).await;
        assert!(tenancy::run(&Team(key.clone()), async {}).await.is_ok());
    })
    .await;
}
