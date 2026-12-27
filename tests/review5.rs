//! Fifth security review (REVIEW-5.md): the seven features added on `beta-4`.
//!
//! - `r5_*` tests are findings. Each asserts the safe behaviour, so it **fails today** on the
//!   drivers its doc comment names, and is `#[ignore]`d. Run them with `-- --ignored`.
//! - `sound_*` tests are attacks that didn't get through. They pass, and run with the suite.
//! - `documents_*` tests record behaviour that isn't a finding but that the docs should state.
//!
//! Every test runs on the driver `TENANCY_TEST_DRIVER` selects. Databases are `tenancy_test_*`,
//! MySQL accounts `tenancy_test_u*`, and files live under this process's temporary directory.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use laravel_rust_tenancy::resolvers::IdentityWrite;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::config::filesystems::LocalDisk;
use laravel::db::AssertSqlSafe;
use laravel::hash::PasswordHash;
use laravel::http::{Redirect, Request};
use laravel::model::{self, model};
use laravel::routing::{Params, Router};
use laravel::session::Session;
use laravel::stream::TryStreamExt as _;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _, TestResponse};
use laravel_rust_tenancy::auth::{TenantUser, TenantUsers};
use laravel_rust_tenancy::default_tenant::{self, TenantDomain, TenantRecord};
use laravel_rust_tenancy::impersonation::{self, Impersonation};
use laravel_rust_tenancy::maintenance::{self, Maintenance};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::provisioning::{IfReady, ProvisionTenant};
use laravel_rust_tenancy::resolvers::{HeaderResolver, SubdomainResolver, TenantFinder, find_with};
use laravel_rust_tenancy::seeders::TenantSeeders;
use laravel_rust_tenancy::storage::{self, TenantDisk};
use laravel_rust_tenancy::{
    Mode, StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, belongs_to_tenant, tenancy,
    tenant_migration, urls,
};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder, database_builder_on, database_url, driver,
    execute, process_key, unique_key, url_or_unreachable, with_cleanup, with_database,
    with_database_name, with_tenants,
};

const APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

fn mismatch(error: &laravel::Error) -> bool {
    is(error, |error| {
        matches!(error, TenancyError::DatabaseIdentityMismatch { .. })
    })
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

// ---------------------------------------------------------------------------------------------
// Database identity: a tenant model that tracks it, with its rows in memory.
// ---------------------------------------------------------------------------------------------

static ROWS: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, HashMap<String, Option<String>>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug)]
struct Shop {
    key: String,
    identity: Option<String>,
}

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn database_identity(&self) -> StoredIdentity {
        StoredIdentity::from_column(self.identity.clone())
    }
}

/// The tenant as its row says now.
fn load(key: &str) -> Shop {
    Shop {
        key: key.to_owned(),
        identity: rows().get(key).cloned().flatten(),
    }
}

struct Shops;

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Ok(rows().get(key.as_str()).cloned().map(|identity| Shop {
            key: key.to_string(),
            identity,
        }))
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        // A compare-and-set under the map's lock, as the contract asks.
        let mut rows = rows();
        Ok(match rows.get_mut(key.as_str()) {
            Some(row) if row.as_deref() == expected => {
                *row = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

/// A tenant seeder that leaves a mark, to show whether it ran.
async fn seed_mark() -> laravel::Result<()> {
    laravel::db::default_connection()?
        .query("INSERT INTO notes (id, body) VALUES (99, 'seeded')")
        .statement()
        .await?;
    Ok(())
}

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(NOTES)).statement().await?;
    Ok(())
}

fn identity_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(Shops));
            app.instance(TenantMigrations::new().add(
                "2026_12_04_000001_create_notes",
                tenant_migration!(create_notes),
            ));
            app.instance(TenantSeeders::new().add("mark", seed_mark));
        })
        .create()
}

const NOTES: &str = "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)";
const SECRET: &str = "the previous owner's secret";

/// Provision `key` for its row and leave one secret note in its database.
async fn provision_with_a_secret(key: &str) {
    tenants().await.provision(&load(key)).await.unwrap();
    Box::pin(tenancy::run(&load(key), async {
        support::query("INSERT INTO notes (id, body) VALUES (1, $1)")
            .bind(SECRET)
            .statement()
            .await
            .unwrap();
    }))
    .await
    .unwrap();
}

/// Note 1 as a request for `shop` reads it.
async fn read_note(shop: &Shop) -> laravel::Result<Option<String>> {
    Box::pin(tenancy::run(shop, async {
        laravel::db::default_connection()?
            .query("SELECT body FROM notes WHERE id = 1")
            .scalar::<String>()
            .await
    }))
    .await?
}

/// The tenant's row is deleted without deprovisioning it, and a new tenant takes the key.
fn orphan_then_take_the_key(key: &str) {
    rows().remove(key);
    rows().insert(key.to_owned(), None);
}

/// **R5-1. Medium. Every driver, database-per-tenant mode, tenants that track identities.**
///
/// A departing tenant with raw SQL sets its own marker to `provisioning`. Its row is then
/// deleted without deprovisioning (the orphan the identity exists for), and a new tenant takes
/// the key. `Owner::check` continues a database that "isn't ready yet" for a tenant with no
/// identity stored, so the documented signup flow (insert the row, dispatch `ProvisionTenant`)
/// adopts the orphan, stores its identity on the new row, and the new tenant is served the old
/// tenant's data. V-7's next member.
#[laravel::test(app = identity_app)]
async fn r5_1_an_orphan_whose_marker_says_provisioning_is_adopted_by_the_next_tenant(
    _app: Application,
) {
    let Some(url) = database_url("r5_1") else {
        return;
    };
    let key = unique_key("r5prov");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        provision_with_a_secret(&key).await;
        // The departing tenant's own SQL, on its own connection, inside its own scope.
        Box::pin(tenancy::run(&load(&key), async {
            execute("UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1").await;
        }))
        .await
        .unwrap();
        orphan_then_take_the_key(&key);

        // The new tenant's signup: its row exists, and the job provisions it.
        let job = ProvisionTenant::new(&TenantKey::parse(&key).unwrap())
            .dispatch_sync()
            .await;
        let stored = rows()[&key].clone();
        let read = read_note(&load(&key)).await;
        assert!(
            job.is_err() && stored.is_none() && !matches!(read, Ok(Some(_))),
            "the orphan was adopted: the job returned {job:?}, the new row now stores identity \
             {stored:?}, and a request for the new tenant read {read:?}"
        );
    })
    .await;
    rows().remove(&key);
}

/// **R5-2. Medium. Every driver, database-per-tenant mode, tenants that track identities.**
///
/// The same orphan with its marker's identity set to `NULL` (by the departing tenant's raw SQL;
/// or a ready database from before identities existed). `Owner::check` returns early for a
/// marker with no identity, so `tenants:migrate` and `tenants:create-database --migrate`, which
/// deployments run for every tenant, give the database a new identity, store it on the new
/// tenant's row, and the new tenant is served the old data.
#[laravel::test(app = identity_app)]
async fn r5_2_an_orphan_whose_marker_has_no_identity_is_adopted_by_tenants_migrate(
    app: Application,
) {
    let Some(url) = database_url("r5_2") else {
        return;
    };
    let key = unique_key("r5null");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        provision_with_a_secret(&key).await;
        Box::pin(tenancy::run(&load(&key), async {
            execute("UPDATE tenant_provisioning SET identity = NULL WHERE id = 1").await;
        }))
        .await
        .unwrap();
        orphan_then_take_the_key(&key);

        // Before the deploy's `tenants:migrate`, the request is refused, as it should be.
        assert!(read_note(&load(&key)).await.is_err());

        let migrate = app
            .command(&format!("tenants:migrate --tenant={key}"))
            .await;
        let stored = rows()[&key].clone();
        let read = read_note(&load(&key)).await;
        assert!(
            stored.is_none() && !matches!(read, Ok(Some(_))),
            "the orphan was adopted by `tenants:migrate` (exit {:?}): the new row now stores \
             identity {stored:?}, and a request for the new tenant read {read:?}",
            migrate.exit_code()
        );
    })
    .await;
    rows().remove(&key);
}

/// An orphan nobody tampered with is refused on every path that could hand it to the tenant
/// that took its key: requests, the job, `resume_provisioning`, and every console command. V-7
/// re-run, with the new commands. (`tenants:record-identity --tenant=KEY` adopts it by design,
/// and says so; without `--tenant` or `--all` it does nothing.)
#[laravel::test(app = identity_app)]
async fn sound_an_untampered_orphan_reaches_nobody(app: Application) {
    let Some(url) = database_url("sound_an_untampered_orphan_reaches_nobody") else {
        return;
    };
    let key = unique_key("r5orph");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        provision_with_a_secret(&key).await;
        orphan_then_take_the_key(&key);

        assert!(mismatch(&read_note(&load(&key)).await.unwrap_err()));
        for if_ready in [IfReady::Refuse, IfReady::Migrate] {
            let error = tenants()
                .await
                .resume_provisioning(&load(&key), if_ready)
                .await
                .unwrap_err();
            assert!(mismatch(&error), "{error:?}");
        }
        assert!(tenants().await.provision(&load(&key)).await.is_err());
        assert!(
            ProvisionTenant::new(&TenantKey::parse(&key).unwrap())
                .dispatch_sync()
                .await
                .is_err()
        );
        for command in [
            format!("tenants:migrate --tenant={key}"),
            format!("tenants:create-database --migrate --tenant={key}"),
            format!("tenants:create-database --tenant={key}"),
            format!("tenants:mark-ready --tenant={key}"),
            format!("tenants:down --tenant={key}"),
            format!("tenants:up --tenant={key}"),
            format!("tenants:seed --tenant={key}"),
            format!("tenants:migrate-fresh --force --tenant={key}"),
            format!("tenants:migrate-fresh --force --seed --tenant={key}"),
        ] {
            app.command(&command)
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("no database identity recorded");
            assert_eq!(rows()[&key], None, "`{command}` stored an identity");
        }
        // Without `--tenant` or `--all` it records nothing.
        app.command("tenants:record-identity")
            .await
            .assert_exit_code(1);
        assert_eq!(rows()[&key], None);
        assert!(mismatch(&read_note(&load(&key)).await.unwrap_err()));

        // Untouched: the secret is still there, nothing was seeded, and it isn't down.
        let direct = support::direct_connection(
            &url,
            &support::database_name(
                laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
                &key,
            ),
        );
        let notes = direct
            .query("SELECT COUNT(*) FROM notes")
            .scalar::<i64>()
            .await
            .unwrap();
        let down = direct
            .query("SELECT COUNT(*) FROM tenant_provisioning WHERE maintenance_since IS NOT NULL")
            .scalar::<i64>()
            .await
            .unwrap();
        direct.close().await;
        assert_eq!((notes, down), (Some(1), Some(0)));
    })
    .await;
    rows().remove(&key);
}

/// Attack 9, the state a drop that failed after every retry leaves: deprovisioning marks the
/// database `dropping`, then clears the stored identity, before the drop, so the database is
/// intact and its tenant has no identity stored. (The
/// failure itself is simulated by producing that state; nothing here makes PostgreSQL refuse a
/// drop.) The tenant is refused everywhere, can't be provisioned over the old database, and a
/// second deprovision finishes the job; only then does provisioning make a new, empty database.
#[laravel::test(app = identity_app)]
async fn sound_a_tenant_whose_drop_failed_is_refused_until_the_drop_is_finished(app: Application) {
    let Some(url) = database_url("sound_a_tenant_whose_drop_failed") else {
        return;
    };
    let key = unique_key("r5drop");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        provision_with_a_secret(&key).await;
        // What `drop_database` does before the drop that then fails: the marker says
        // `dropping`, then the identity is cleared.
        let direct = support::direct_connection(&url, &tenant_database(&key));
        direct
            .query("UPDATE tenant_provisioning SET status = 'dropping' WHERE id = 1")
            .statement()
            .await
            .unwrap();
        direct.close().await;
        rows().insert(key.clone(), None);

        // Requests check readiness first: a database being dropped isn't ready.
        let refused = read_note(&load(&key)).await.unwrap_err();
        assert!(
            is(&refused, |error| matches!(
                error,
                TenancyError::TenantNotReady { .. }
            )),
            "{refused:?}"
        );
        assert!(tenants().await.provision(&load(&key)).await.is_err());
        for if_ready in [IfReady::Refuse, IfReady::Migrate] {
            let error = tenants()
                .await
                .resume_provisioning(&load(&key), if_ready)
                .await
                .unwrap_err();
            assert!(mismatch(&error), "{error:?}");
        }
        for (command, says) in [
            ("tenants:migrate", "no database identity recorded"),
            // A scope, like a request, checks readiness first.
            ("tenants:seed", "isn't ready"),
        ] {
            app.command(&format!("{command} --tenant={key}"))
                .await
                .assert_exit_code(1)
                .assert_error_output_contains(says);
        }

        // The retry drops it; a new tenant then gets a new database.
        let report = tenants().await.deprovision(&load(&key)).await.unwrap();
        assert!(report.dropped);
        tenants().await.provision(&load(&key)).await.unwrap();
        assert_eq!(
            read_note(&load(&key)).await.unwrap(),
            None,
            "a new, empty database"
        );

        // `tenants:migrate-fresh` finishes the drop too, and makes the new database (V10-3).
        let direct = support::direct_connection(&url, &tenant_database(&key));
        direct
            .query("UPDATE tenant_provisioning SET status = 'dropping' WHERE id = 1")
            .statement()
            .await
            .unwrap();
        direct.close().await;
        rows().insert(key.clone(), None);
        app.command(&format!("tenants:migrate-fresh --force --tenant={key}"))
            .await
            .assert_successful();
        assert_eq!(read_note(&load(&key)).await.unwrap(), None);
    })
    .await;
    rows().remove(&key);
}

/// A tenant with raw SQL copies another tenant's identity into its own marker. Which database a
/// key reaches never changes: with its own row it's refused at the next check, and even with a
/// row forged to carry the copied identity it gets its own database, not the other tenant's.
#[laravel::test(app = identity_app)]
async fn sound_copying_another_tenants_identity_reaches_only_your_own_database(_app: Application) {
    let Some(url) = database_url("sound_copying_another_tenants_identity") else {
        return;
    };
    let (a, b) = (unique_key("r5cpa"), unique_key("r5cpb"));
    rows().insert(a.clone(), None);
    rows().insert(b.clone(), None);
    with_cleanup(&url, &[a.clone(), b.clone()], async {
        provision_with_a_secret(&a).await;
        provision_with_a_secret(&b).await;
        let theirs = rows()[&b].clone().unwrap();
        Box::pin(tenancy::run(&load(&a), async {
            support::query("UPDATE tenant_provisioning SET identity = $1 WHERE id = 1")
                .bind(theirs.clone())
                .statement()
                .await
                .unwrap();
        }))
        .await
        .unwrap();

        // A row forged to carry B's identity still reaches A's database.
        let forged = Shop {
            key: a.clone(),
            identity: Some(theirs),
        };
        let reached = Box::pin(tenancy::run(&forged, support::current_database()))
            .await
            .unwrap();
        assert!(reached.ends_with(&a), "{reached}");
        // A's real row no longer matches its marker: refused once it's registered afresh.
        assert!(mismatch(&read_note(&load(&a)).await.unwrap_err()));
        // B is unaffected.
        assert_eq!(read_note(&load(&b)).await.unwrap().as_deref(), Some(SECRET));
    })
    .await;
    rows().remove(&a);
    rows().remove(&b);
}

// ---------------------------------------------------------------------------------------------
// Maintenance
// ---------------------------------------------------------------------------------------------

fn plain_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                    .group(|route| {
                        route.get("/hello", || async { tenancy::require_key() });
                    });
            });
        })
        .create()
}

async fn hello(app: &Application, key: &str) -> TestResponse {
    app.get("/hello").header("x-tenant", key).await
}

async fn entry(key: &str) -> laravel_rust_tenancy::TenantEntry {
    tenants()
        .await
        .find(&TenantKey::parse(key).unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// The statements that make a tenant's marker forget maintenance as soon as it's written.
fn immunity_trigger() -> Vec<&'static str> {
    match driver() {
        TestDriver::Postgres => vec![
            "CREATE FUNCTION r5_stay_up() RETURNS trigger LANGUAGE plpgsql AS \
             'BEGIN NEW.maintenance_since := NULL; RETURN NEW; END'",
            "CREATE TRIGGER r5_stay_up BEFORE UPDATE ON tenant_provisioning \
             FOR EACH ROW EXECUTE FUNCTION r5_stay_up()",
        ],
        TestDriver::MySql => vec![
            "CREATE TRIGGER r5_stay_up BEFORE UPDATE ON tenant_provisioning \
             FOR EACH ROW SET NEW.maintenance_since = NULL",
        ],
        TestDriver::Sqlite => vec![
            "CREATE TRIGGER r5_stay_up AFTER UPDATE ON tenant_provisioning BEGIN \
             UPDATE tenant_provisioning SET maintenance_since = NULL WHERE id = 1; END",
        ],
    }
}

/// **R5-3. Low. Every driver, database-per-tenant mode.**
///
/// The maintenance state is a column in the tenant's own database. A tenant with raw SQL puts a
/// trigger on its marker that clears `maintenance_since` on every write. `tenants:down` then
/// reports success, the process that ran it refuses the tenant (it notes the state locally),
/// and every other process, which reads the marker, goes on serving it, also with
/// `check_tenant_maintenance_per_request`. A tenant taken down on purpose (to suspend it, or
/// while it's restored) stays up.
#[laravel::test(app = plain_app)]
#[ignore = "R5-3: documented, not fixed (known limits): the state lives where the tenant can write it"]
async fn r5_3_a_tenant_makes_itself_immune_to_maintenance_with_a_trigger(app: Application) {
    let Some(url) = database_url("r5_3") else {
        return;
    };
    with_tenants(&url, &["r5imm"], |teams| async move {
        let team = teams[0].clone();
        let planted: laravel::Result<()> = Box::pin(tenancy::run(&team, async {
            for sql in immunity_trigger() {
                laravel::db::default_connection()?
                    .query(sql)
                    .unprepared()
                    .await?;
            }
            Ok(())
        }))
        .await
        .unwrap();
        planted.expect("the tenant's own DDL in its own database");

        app.command(&format!("tenants:down --tenant={}", team.0))
            .await
            .assert_successful();
        // What every other process reads: the marker.
        let recorded = maintenance::status(&entry(&team.0).await).await.unwrap();
        assert!(
            recorded.is_some(),
            "`tenants:down` succeeded, but the tenant's marker says it isn't down: every other \
             process serves it"
        );
    })
    .await;
}

/// **R5-4. Low. Every driver, database-per-tenant mode.**
///
/// The state lives in the database `tenants:migrate-fresh` drops. A tenant an operator took down
/// comes back up the moment its database is recreated, before `--seed` runs and before
/// `tenants:up`.
#[laravel::test(app = plain_app)]
async fn r5_4_migrate_fresh_brings_a_tenant_out_of_maintenance(app: Application) {
    let Some(url) = database_url("r5_4") else {
        return;
    };
    with_tenants(&url, &["r5fresh"], |teams| async move {
        let key = teams[0].0.clone();
        hello(&app, &key).await.assert_status(200);
        maintenance::down(&entry(&key).await, Maintenance::new().message("restoring"))
            .await
            .unwrap();
        hello(&app, &key).await.assert_status(503);

        app.command(&format!("tenants:migrate-fresh --force --tenant={key}"))
            .await
            .assert_successful();
        let after = hello(&app, &key).await;
        assert_eq!(
            after.status().as_u16(),
            503,
            "the tenant was down for maintenance; after `tenants:migrate-fresh` it's served again"
        );
    })
    .await;
}

/// A tenant that is down is refused before its handler on every request, and the state survives
/// the process forgetting the connection (it's read again from the marker). Console commands and
/// `tenancy::run` still reach it, as the docs say.
#[laravel::test(app = plain_app)]
async fn sound_a_tenant_in_maintenance_is_refused_until_it_is_brought_up(app: Application) {
    let Some(url) = database_url("sound_a_tenant_in_maintenance") else {
        return;
    };
    with_tenants(&url, &["r5down", "r5other"], |teams| async move {
        let (down, other) = (teams[0].0.clone(), teams[1].0.clone());
        maintenance::down(&entry(&down).await, Maintenance::new().retry_after(5))
            .await
            .unwrap();
        for _ in 0..3 {
            hello(&app, &down).await.assert_status(503);
        }
        hello(&app, &other).await.assert_status(200);
        // Documented: operators' own code still reaches a tenant that is down.
        Box::pin(tenancy::run(&teams[0], async { tenancy::require_key() }))
            .await
            .unwrap()
            .unwrap();
        maintenance::up(&entry(&down).await).await.unwrap();
        hello(&app, &down).await.assert_status(200);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Tenant URLs
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Site {
    key: &'static str,
    domain: Option<&'static str>,
}

impl Tenant for Site {
    fn tenant_key(&self) -> String {
        self.key.to_owned()
    }

    fn primary_domain(&self) -> Option<String> {
        self.domain.map(str::to_owned)
    }
}

fn urls_app() -> Application {
    database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
        config.central_domains = vec!["saas.test".into(), "portal.saas.test".into()];
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "https://saas.test"),
    ]))
    .create()
}

/// **R5-5. Low. Every driver, both modes.**
///
/// `urls::origin` refuses a *primary domain* that is a central domain, and nothing else:
///
/// - a tenant whose **key** is the first label of a central domain (`portal`, with
///   `portal.saas.test` central) gets URLs on that central domain;
/// - a tenant whose stored primary domain is **another tenant's subdomain**
///   (`globex.saas.test`, stored for `acme`) gets URLs on that tenant's host.
///
/// Links a job mails to the tenant's users (password resets, invitations, signed links) then
/// point at a host the tenant doesn't own.
#[laravel::test(app = urls_app)]
async fn r5_5_tenant_urls_point_at_hosts_the_tenant_does_not_own(_app: Application) {
    let mut wrong = Vec::new();
    let portal = Site {
        key: "portal",
        domain: None,
    };
    if let Ok(origin) = urls::origin(&portal) {
        wrong.push(format!("tenant `portal` gets {origin}, a central domain"));
    }
    let squatter = Site {
        key: "acme",
        domain: Some("globex.saas.test"),
    };
    if let Ok(url) = urls::to(&squatter, "/reset-password") {
        wrong.push(format!(
            "tenant `acme` gets {url}, tenant `globex`'s subdomain"
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("; "));
}

/// What tenant data can't do to a URL: a primary domain can't carry a scheme, user, port, path,
/// query or anything but a host name, and can't be a central domain in any spelling; a reserved
/// or invalid key builds nothing; the scheme is `http` or `https` from configuration, never from
/// a request; and a path can't name another host.
#[laravel::test(app = urls_app)]
async fn sound_tenant_data_cannot_bend_a_tenant_url(_app: Application) {
    for domain in [
        "",
        " ",
        "saas.test",
        "SAAS.test.",
        "saas.test:443",
        "Portal.Saas.Test",
        "evil.test/path",
        "evil.test?x=1",
        "evil.test#x",
        "user@evil.test",
        "user:pass@evil.test",
        "https://evil.test",
        "//evil.test",
        "evil.test\\@saas.test",
        "ev il.test",
        "évil.test",
        "evil.test\r\nX: y",
        "[::1]",
    ] {
        let site = Site {
            key: "acme",
            domain: Some(domain),
        };
        assert!(urls::origin(&site).is_err(), "{domain:?} was accepted");
    }
    for key in ["admin", "www", "Acme", "a.b", "a/b", "", "a b"] {
        let site = Site { key, domain: None };
        assert!(urls::origin(&site).is_err(), "{key:?} was accepted");
    }
    let acme = Site {
        key: "acme",
        domain: None,
    };
    assert_eq!(urls::origin(&acme).unwrap(), "https://acme.saas.test");
    for path in [
        "//evil.test",
        "/\\evil.test",
        "https://evil.test",
        "@evil.test",
        ".evil.test",
        ":8080/x",
        "/%2F%2Fevil.test",
        "/%5Cevil.test",
        "/a\r\nb",
        "",
    ] {
        assert!(urls::to(&acme, path).is_err(), "{path:?} was accepted");
    }
    assert_eq!(
        urls::to(&acme, "/@evil.test").unwrap(),
        "https://acme.saas.test/@evil.test"
    );
}

// ---------------------------------------------------------------------------------------------
// Storage: a local disk rooted in this process's temporary directory.
// ---------------------------------------------------------------------------------------------

/// The disk's root, and a directory beside it that no tenant path may reach. Both are inside the
/// fresh temporary directory this test process made.
fn storage_dirs(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = support::sqlite_dir();
    let (root, outside) = (
        base.join(format!("review5_{label}_disk")),
        base.join(format!("review5_{label}_outside")),
    );
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    (root, outside)
}

fn storage_app() -> Application {
    storage_app_in("paths")
}

fn links_app() -> Application {
    storage_app_in("links")
}

fn storage_app_in(label: &str) -> Application {
    let (root, _) = storage_dirs(label);
    database_builder(&support::unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_config(move |config, _env| {
        config.filesystems.add_disk(
            "files",
            LocalDisk::new(root.to_str().unwrap())
                .mount("/files")
                .public(),
        );
    })
    .create()
}

/// Every regular file under `directory`, relative to it.
fn walk(directory: &std::path::Path) -> Vec<String> {
    fn visit(base: &std::path::Path, directory: &std::path::Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                visit(base, &path, found);
            } else if kind.is_file() {
                found.push(path.strip_prefix(base).unwrap().display().to_string());
            }
        }
    }
    let mut found = Vec::new();
    visit(directory, directory, &mut found);
    found.sort();
    found
}

async fn listed(disk: &TenantDisk) -> Vec<String> {
    let mut files: Vec<String> = disk.all_files("").unwrap().try_collect().await.unwrap();
    files.sort();
    files
}

/// Traversal, absolute paths, encoded separators, look-alike dots, prefixes of other keys,
/// listing, deleting, URLs and the purge: nothing a tenant passes as a path leaves its prefix,
/// and nothing done to `acme` touches `acme2`, `acme-x` or `acme_x`.
#[laravel::test(app = storage_app)]
async fn sound_no_path_leaves_a_tenants_storage_prefix(_app: Application) {
    let (root, outside) = storage_dirs("paths");
    std::fs::write(outside.join("secret.txt"), "outside").unwrap();
    let keys = ["r5acme", "r5acme2", "r5acme-x", "r5acme_x"];
    let teams: Vec<Team> = keys.iter().map(|key| Team((*key).to_owned())).collect();
    for team in &teams {
        let body = format!("{}'s file", team.0);
        Box::pin(tenancy::run(team, async {
            storage::disk("files")?.put("docs/own.txt", body).await
        }))
        .await
        .unwrap()
        .unwrap();
    }

    let acme = teams[0].clone();
    // The outside file by its absolute path, and by climbing out of the disk's root.
    let absolute = outside.join("secret.txt").display().to_string();
    Box::pin(tenancy::run(&acme, async {
        let disk = storage::disk("files").unwrap();
        // Refused before the disk sees them.
        for path in [
            absolute.as_str(),
            "..",
            "../r5acme2/docs/own.txt",
            "docs/../../r5acme2/docs/own.txt",
            "docs/../../../review5_paths_outside/secret.txt",
            "/review5_paths_outside/secret.txt",
            "//r5acme2/docs/own.txt",
            "./docs/own.txt",
            "docs//own.txt",
            "docs/./own.txt",
            "docs\\..\\..\\r5acme2\\docs\\own.txt",
            "..\\r5acme2",
            "docs/own.txt\0.png",
            "docs/\u{7f}",
            "a\n../b",
            "",
            "/",
        ] {
            let refused = |error: &laravel::Error| {
                is(error, |error| {
                    matches!(error, TenancyError::OutsideTenantStorage { .. })
                })
            };
            assert!(refused(&disk.get(path).await.unwrap_err()), "get {path:?}");
            assert!(
                refused(&disk.put(path, "x").await.unwrap_err()),
                "put {path:?}"
            );
            assert!(
                refused(&disk.delete(path).await.unwrap_err()),
                "delete {path:?}"
            );
            assert!(refused(&disk.url(path).await.unwrap_err()), "url {path:?}");
            assert!(
                refused(&disk.copy("docs/own.txt", path).await.unwrap_err()),
                "copy to {path:?}"
            );
            assert!(
                refused(&disk.move_to(path, "docs/x.txt").await.unwrap_err()),
                "move from {path:?}"
            );
            assert!(
                refused(&disk.delete_directory(path).await.unwrap_err()),
                "delete_directory {path:?}"
            );
            assert!(
                refused(&storage::path(path).unwrap_err()),
                "storage::path {path:?}"
            );
            if !path.is_empty() {
                assert!(disk.files(path).is_err(), "files {path:?}");
            }
        }

        // Taken literally: an encoded or look-alike separator is a file name, inside the prefix.
        for path in [
            "%2e%2e/%2e%2e/r5acme2/docs/own.txt",
            "..%2fr5acme2",
            "%2Freview5_paths_outside%2Fsecret.txt",
            "\u{ff0e}\u{ff0e}/r5acme2/docs/own.txt",
            "..\u{2215}r5acme2",
            "docs/..own",
        ] {
            disk.put(path, "literal").await.unwrap();
            assert_eq!(&disk.get(path).await.unwrap()[..], b"literal", "{path:?}");
        }
        let url = disk
            .url("%2e%2e/%2e%2e/r5acme2/docs/own.txt")
            .await
            .unwrap();
        assert!(
            url.contains("/files/tenants/r5acme/%252e%252e/%252e%252e/"),
            "{url}"
        );

        // Listing shows only its own files, relative to its prefix.
        let own = listed(&disk).await;
        assert!(own.contains(&"docs/own.txt".to_owned()), "{own:?}");
        assert!(
            own.iter().all(|path| !path.starts_with("tenants")),
            "{own:?}"
        );
        assert_eq!(
            &disk.get("docs/own.txt").await.unwrap()[..],
            b"r5acme's file"
        );

        // Another tenant's disk, used here.
        let theirs =
            TenantDisk::for_tenant(&TenantKey::parse("r5acme2").unwrap(), "files").unwrap();
        assert!(theirs.get("docs/own.txt").await.is_err());
        assert!(theirs.delete_all().await.is_err());
    }))
    .await
    .unwrap();

    // Everything written so far is under a tenant's own directory, and nothing is outside.
    for file in walk(&root) {
        assert!(file.starts_with("tenants/r5acme"), "{file}");
    }
    assert_eq!(walk(&outside), ["secret.txt"]);

    // A disk made in one scope, used in another or in none.
    let carried = Box::pin(tenancy::run(&acme, async { storage::disk("files") }))
        .await
        .unwrap()
        .unwrap();
    assert!(carried.get("docs/own.txt").await.is_err());
    assert!(
        Box::pin(tenancy::run(&teams[1], carried.get("docs/own.txt")))
            .await
            .unwrap()
            .is_err()
    );
    assert!(storage::disk("files").is_err());

    // The purge: all of one tenant's files, and no one else's.
    TenantDisk::for_tenant(&TenantKey::parse("r5acme").unwrap(), "files")
        .unwrap()
        .delete_all()
        .await
        .unwrap();
    let left = walk(&root);
    assert!(
        left.iter().all(|file| !file.starts_with("tenants/r5acme/")),
        "{left:?}"
    );
    for key in &keys[1..] {
        assert!(
            left.contains(&format!("tenants/{key}/docs/own.txt")),
            "purging r5acme deleted {key}'s file: {left:?}"
        );
    }
}

/// Symlinks inside a tenant's prefix (which the package never creates; this needs write access
/// to the disk's directory). One that leaves the disk's root isn't followed. One that points at
/// another tenant's directory **inside** the root is followed for reads and writes by the
/// framework's local disk, which confines paths to the disk, not to the tenant's prefix; the
/// purge and listings don't follow it. Recorded, not counted as a finding: see REVIEW-5.md.
#[cfg(unix)]
#[laravel::test(app = links_app)]
async fn documents_symlinks_inside_a_tenants_prefix(_app: Application) {
    let (root, outside) = storage_dirs("links");
    std::fs::write(outside.join("escape.txt"), "outside the disk").unwrap();
    let (a, b) = (Team("r5linka".into()), Team("r5linkb".into()));
    for team in [&a, &b] {
        Box::pin(tenancy::run(team, async {
            storage::disk("files")?.put("own.txt", "mine").await
        }))
        .await
        .unwrap()
        .unwrap();
    }
    let prefix = root.join("tenants/r5linka");
    std::os::unix::fs::symlink(&outside, prefix.join("out")).unwrap();
    std::os::unix::fs::symlink("../r5linkb", prefix.join("peer")).unwrap();

    Box::pin(tenancy::run(&a, async {
        let disk = storage::disk("files").unwrap();
        // Out of the disk: never.
        assert!(disk.get("out/escape.txt").await.is_err());
        assert!(disk.put("out/planted.txt", "x").await.is_err());
        // Listings skip symlinks.
        assert_eq!(listed(&disk).await, ["own.txt"]);
        // Into a sibling tenant's directory, inside the disk: followed.
        let through = disk.get("peer/own.txt").await;
        assert!(
            through.is_ok(),
            "the framework's local disk no longer follows a symlink inside the root: update \
             REVIEW-5.md ({through:?})"
        );
    }))
    .await
    .unwrap();
    assert!(!outside.join("planted.txt").exists());

    // The purge removes the links, not what they point at.
    TenantDisk::for_tenant(&TenantKey::parse("r5linka").unwrap(), "files")
        .unwrap()
        .delete_all()
        .await
        .unwrap();
    assert!(outside.join("escape.txt").exists());
    assert!(root.join("tenants/r5linkb/own.txt").exists());
}

fn purge_app() -> Application {
    let (root, _) = storage_dirs("purge");
    database_builder(&url_or_unreachable(), |config| {
        config.delete_storage_on_deprovision = vec!["files".into()];
    })
    .with_config(move |config, _env| {
        config
            .filesystems
            .add_disk("files", LocalDisk::new(root.to_str().unwrap()));
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

/// Deprovisioning `k` deletes `k`'s files and leaves `k2`, `k-x` and `k_x` alone.
#[laravel::test(app = purge_app)]
async fn sound_the_deprovision_purge_deletes_one_tenants_files_only(_app: Application) {
    let Some(url) = database_url("sound_the_deprovision_purge") else {
        return;
    };
    let key = unique_key("r5pg");
    let keys = vec![
        key.clone(),
        format!("{key}2"),
        format!("{key}-x"),
        format!("{key}_x"),
    ];
    support::with_keys(&url, keys.clone(), |teams| async move {
        for team in &teams {
            Box::pin(tenancy::run(team, async {
                storage::disk("files")?.put("a/b.txt", "x").await
            }))
            .await
            .unwrap()
            .unwrap();
        }
        let report = tenants().await.deprovision(&teams[0]).await.unwrap();
        assert_eq!(report.deleted_storage, ["files"]);
        let left = walk(&storage_dirs("purge").0);
        assert!(
            !left
                .iter()
                .any(|file| file.starts_with(&format!("tenants/{key}/"))),
            "{left:?}"
        );
        for other in &keys[1..] {
            assert!(
                left.contains(&format!("tenants/{other}/a/b.txt")),
                "{left:?}"
            );
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Impersonation and tenant domains: an application with its own central database.
// ---------------------------------------------------------------------------------------------

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

async fn find_user(id: String) -> laravel::Result<Option<User>> {
    let Ok(id) = id.parse::<i64>() else {
        return Ok(None);
    };
    User::for_tenant()?.filter(User::id.eq(id)).first().await
}

async fn consume(Params(token): Params<String>, request: Request) -> laravel::Result<Redirect> {
    impersonation::consume::<User, _, _>(request, &token, find_user).await
}

async fn me(auth: Auth<User>, session: Session) -> laravel::Result<String> {
    let who = auth
        .user()
        .await?
        .map_or_else(|| "guest".to_owned(), |user| user.email);
    Ok(match impersonation::current(&session) {
        Some(by) => format!("{who} impersonated by {}", by.started_by),
        None => who,
    })
}

async fn previous(session: Session) -> String {
    session.previous_url().unwrap_or_default()
}

fn web_routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams))
        .middleware(BindSessionToTenant)
        .group(|route| {
            route.get("/impersonate/{token}", consume);
            route.get("/me", me);
            route.get("/previous", previous);
        });
}

fn central_name(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r5_{label}")))
}

fn web_app(label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_name(label)),
        |config| {
            config.central_domains = vec!["saas.test".into()];
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
        ("APP_URL", "http://saas.test"),
    ]))
    .with_migrations(impersonation::migrations())
    .with_migrations(default_tenant::migrations())
    .with_migrations(default_tenant::domain_migrations())
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .with_routing(|routing, _config| {
        routing.web(web_routes);
    })
    .create()
}

fn mint_app() -> Application {
    web_app("mint")
}

fn imp_app() -> Application {
    web_app("imp")
}

fn domain_app() -> Application {
    web_app("dom")
}

const USERS: &str = "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
                     email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)";

async fn make_user(team: &Team, email: &'static str) {
    let key = team.0.clone();
    Box::pin(tenancy::run(team, async move {
        execute(USERS).await;
        support::query("INSERT INTO users (id, tenant_id, email, password) VALUES (1, $1, $2, $3)")
            .bind(key)
            .bind(email)
            .bind("not a hash")
            .statement()
            .await
            .unwrap();
    }))
    .await
    .unwrap();
}

fn host(team: &Team) -> String {
    format!("{}.saas.test", team.0)
}

async fn get(app: &Application, host: &str, path: &str) -> TestResponse {
    app.get(format!("http://{host}{path}")).await
}

async fn get_with(app: &Application, host: &str, path: &str, from: &TestResponse) -> TestResponse {
    app.get(format!("http://{host}{path}"))
        .with_cookies_from(from)
        .await
}

async fn token_for(team: &Team) -> String {
    Impersonation::new::<User>(team, 1)
        .started_by("support:7")
        .redirect_to("/me")
        .unwrap()
        .create()
        .await
        .unwrap()
        .secret()
        .to_owned()
}

/// **R5-6. Low. Every driver, both modes.**
///
/// The docs say the central side creates the token and that deciding who may impersonate is the
/// application's job. Nothing in the package tells the two sides apart: `Impersonation::create`
/// wraps its insert in `tenancy::central`, so it works from inside any tenant's scope, for any
/// tenant. Code running as tenant A (a handler, a job, a seeder) that reaches it with a tenant
/// and a user ID of its choosing gets a link that signs in as tenant B's user.
#[laravel::test(app = mint_app)]
async fn r5_6_code_in_one_tenants_scope_mints_a_token_for_another_tenant(app: Application) {
    let Some(url) = database_url("r5_6") else {
        return;
    };
    with_database(&url, &central_name("mint"), async {
        app.command("migrate").await.assert_successful();
        with_tenants(&url, &["r5ma", "r5mb"], |teams| async move {
            let (a, b) = (teams[0].clone(), teams[1].clone());
            make_user(&a, "a@acme.test").await;
            make_user(&b, "b@globex.test").await;

            let victim = b.clone();
            let minted = Box::pin(tenancy::run(&a, async move {
                Impersonation::new::<User>(&victim, 1)
                    .started_by("tenant a's code")
                    .create()
                    .await
            }))
            .await
            .unwrap();
            let outcome = match &minted {
                Err(_) => "refused".to_owned(),
                Ok(token) => {
                    let signed_in =
                        get(&app, &host(&b), &format!("/impersonate/{}", token.secret())).await;
                    get_with(&app, &host(&b), "/me", &signed_in).await.text()
                }
            };
            assert!(
                minted.is_err(),
                "inside tenant A's scope, `Impersonation::create` made a token for tenant B; \
                 consuming it on B's host signed in as: {outcome}"
            );
        })
        .await;
    })
    .await;
}

/// The consume side, attacked: a forwarded host, another tenant's host, a planted session, a
/// tenant in maintenance, reuse, and what's left behind in the session.
#[laravel::test(app = imp_app)]
async fn sound_a_token_works_once_on_its_own_tenants_host_and_nowhere_else(app: Application) {
    let Some(url) = database_url("sound_a_token_works_once") else {
        return;
    };
    with_database(&url, &central_name("imp"), async {
        app.command("migrate").await.assert_successful();
        with_tenants(&url, &["r5ia", "r5ib"], |teams| async move {
            let (a, b) = (teams[0].clone(), teams[1].clone());
            make_user(&a, "a@acme.test").await;
            make_user(&b, "b@globex.test").await;

            // B's host with A's host forwarded: the tenant is B, and the token is A's.
            let token = token_for(&a).await;
            app.get(format!("http://{}/impersonate/{token}", host(&b)))
                .header("x-forwarded-host", host(&a))
                .await
                .assert_status(403);
            // The central host with a tenant's host forwarded.
            let central = app
                .get(format!("http://saas.test/impersonate/{token}"))
                .header("x-forwarded-host", host(&a))
                .await;
            assert!(matches!(central.status().as_u16(), 403 | 404));

            // While A is down for maintenance the route isn't reached, and the token isn't spent.
            maintenance::down(&entry(&a.0).await, Maintenance::new())
                .await
                .unwrap();
            get(&app, &host(&a), &format!("/impersonate/{token}"))
                .await
                .assert_status(503);
            maintenance::up(&entry(&a.0).await).await.unwrap();

            // A session an attacker planted before the operator followed the link: after the
            // sign-in it's a guest's, on either tenant.
            let planted = get(&app, &host(&a), "/me").await;
            planted.assert_see("guest");
            let signed_in = app
                .get(format!("http://{}/impersonate/{token}", host(&a)))
                .with_cookies_from(&planted)
                .await;
            signed_in.assert_redirect_to("/me");
            get_with(&app, &host(&a), "/me", &signed_in)
                .await
                .assert_see("a@acme.test impersonated by support:7");
            // Recorded, not a finding: until the next page, the session's "previous URL" is the
            // consume URL, token included. The token is spent by then (below).
            let previous = get_with(&app, &host(&a), "/previous", &signed_in)
                .await
                .text();
            assert!(
                previous.ends_with(&format!("/impersonate/{token}")),
                "the session no longer keeps the consume URL: update REVIEW-5.md ({previous})"
            );
            get_with(&app, &host(&a), "/me", &planted)
                .await
                .assert_see("guest");
            // The impersonated session on B's host: refused by the binding, not user 1 of B.
            get_with(&app, &host(&b), "/me", &signed_in)
                .await
                .assert_status(403);

            // Spent: again, and on the other tenant.
            get(&app, &host(&a), &format!("/impersonate/{token}"))
                .await
                .assert_status(403);
            get(&app, &host(&b), &format!("/impersonate/{token}"))
                .await
                .assert_status(403);

            // A selector that exists with the wrong secret, and one that doesn't: the same answer.
            let fresh = token_for(&a).await;
            let (selector, verifier) = fresh.split_once('.').unwrap();
            let wrong_secret = format!("{selector}.{}", "A".repeat(verifier.len()));
            let wrong_selector = format!("{}.{verifier}", "A".repeat(selector.len()));
            let one = get(&app, &host(&a), &format!("/impersonate/{wrong_secret}")).await;
            let two = get(&app, &host(&a), &format!("/impersonate/{wrong_selector}")).await;
            assert_eq!((one.status().as_u16(), two.status().as_u16()), (403, 403));
            assert_eq!(one.text(), two.text(), "the two refusals read differently");
        })
        .await;
    })
    .await;
}

/// **R5-7. Medium on MySQL. Sound on PostgreSQL and SQLite. Both modes.**
///
/// `tenant_domains.domain` has the server's default collation, and `find_domain` returns the
/// row the database says is equal. On MySQL that collation (`utf8mb4_0900_ai_ci`) ignores
/// accents, and `TenantDomain::attach` accepts any characters. So a tenant that attaches
/// `àcmé-….test` (a domain it can really own, as `xn--…`) is the tenant every request for
/// `acme-….test` resolves to, and the owner of `acme-….test` can't attach it: the unique index
/// says it's taken. The key column got a binary collation after R4-14; this one didn't.
#[laravel::test(app = domain_app)]
async fn r5_7_a_lookalike_domain_resolves_another_tenants_host(app: Application) {
    let Some(url) = database_url("r5_7") else {
        return;
    };
    with_database(&url, &central_name("dom"), async {
        app.command("migrate").await.assert_successful();
        let (attacker, victim) = (unique_key("r5att"), unique_key("r5vic"));
        TenantRecord::register(&attacker, "Attacker").await.unwrap();
        TenantRecord::register(&victim, "Victim").await.unwrap();
        let pid = std::process::id();
        let (lookalike, real) = (format!("àcmé-{pid}.test"), format!("acme-{pid}.test"));

        // Fixed: `attach` takes ASCII host names only, and says to use punycode.
        let refused = TenantDomain::attach(&lookalike, &attacker).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.to_string().contains("punycode")),
            "{refused:?}"
        );
        // A row written around `attach` (raw SQL, an older release) still can't capture the host:
        // the column compares bytes, and `find_domain` checks the row it gets.
        let (planted, owner) = (lookalike.clone(), attacker.clone());
        Box::pin(tenancy::central(async move {
            TenantDomain::create()
                .domain(planted)
                .tenant_key(owner)
                .await
        }))
        .await
        .unwrap();
        let resolved = default_tenant::find_domain(real.clone()).await.unwrap();
        let claim = TenantDomain::attach(&real, &victim).await;
        assert!(
            resolved.is_none() && claim.is_ok(),
            "a request for {real} resolves to {resolved:?} (the tenant that attached \
             {lookalike}), and its owner attaching it got: {:?}",
            claim.err().map(|error| error.to_string())
        );
        assert_eq!(
            default_tenant::find_domain(real).await.unwrap(),
            Some(victim)
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// MySQL: a user per tenant. These return early on other drivers.
// ---------------------------------------------------------------------------------------------

fn users_app() -> Application {
    users_app_on("users")
}

fn users_app_on(label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_name(label)),
        |config| {
            config.tenant_database_users = driver() == TestDriver::MySql;
            config.tenant_user_prefix = format!("{PREFIX}u");
            config.mysql_tenant_user_host = "%".into();
            // The server is on its own: no backstop.
            config.sql_backstop = driver() != TestDriver::MySql;
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
    ]))
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

fn tampered_app() -> Application {
    users_app_on("tamper")
}

/// `key`'s MySQL user and password, read and decrypted as the application does.
async fn credentials(key: &str) -> (String, String) {
    let row = laravel::db::connection(CENTRAL)
        .unwrap()
        .query("SELECT username, password FROM tenant_database_users WHERE tenant_key = ?")
        .bind(key)
        .select_one()
        .await
        .unwrap()
        .expect("the tenant's credentials");
    let username: String = row.try_get("username").unwrap();
    let encrypted: String = row.try_get("password").unwrap();
    (
        username,
        laravel::crypt::decrypt_string(&encrypted).unwrap(),
    )
}

/// A connection to `database` as `user`, outside the package.
fn connect_as(url: &str, user: &str, password: &str, database: &str) -> laravel::db::Connection {
    laravel::db::manager()
        .connect(ConnectionConfig::new(support::url_logging_in(
            url, database, user, password,
        )))
        .unwrap()
}

async fn column(connection: &laravel::db::Connection, sql: &str) -> laravel::Result<Vec<String>> {
    Ok(connection
        .query(AssertSqlSafe(sql.to_owned()))
        .select()
        .await?
        .iter()
        .filter_map(|row| row.try_get::<String>("v").ok())
        .collect())
}

fn tenant_database(key: &str) -> String {
    support::database_name(
        laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
        key,
    )
}

/// Attack 2, as the tenant's own MySQL user on a raw connection, with no package code between
/// it and the server: qualified names, `USE`, prepared statements, views, routines with either
/// kind of rights, a definer it isn't, handlers, locks, `SHOW`, `information_schema`,
/// `performance_schema`, the grant tables, the central database and its credentials table, a
/// database whose name its own matches as a pattern, and account statements. Its grants are
/// exactly `USAGE` and its own database.
#[laravel::test(app = users_app)]
async fn sound_mysql_a_tenants_user_reaches_its_own_database_and_nothing_else(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("sound_mysql_a_tenants_user") else {
        return;
    };
    with_database(&url, &central_name("users"), async {
        app.command("migrate").await.assert_successful();
        // `_` is a wildcard in a grant: `…w_1` must not open `…wx1`.
        let stem = unique_key("r5w");
        let (a, b) = (format!("{stem}_1"), format!("{stem}x1"));
        with_cleanup(&url, &[a.clone(), b.clone()], async {
            for key in [&a, &b] {
                let team = Team(key.clone());
                tenants().await.provision(&team).await.unwrap();
                Box::pin(tenancy::run(&team, async {
                    execute(NOTES).await;
                    execute("INSERT INTO notes (id, body) VALUES (1, 'private')").await;
                }))
                .await
                .unwrap();
            }
            let (mine, theirs, central) = (tenant_database(&a), tenant_database(&b), central_name("users"));
            let (user, password) = credentials(&a).await;
            let (their_user, _) = credentials(&b).await;
            let raw = connect_as(&url, &user, &password, &mine);
            assert_eq!(
                column(&raw, "SELECT body AS v FROM notes").await.unwrap(),
                ["private"]
            );

            let mut reached = Vec::new();
            for other in [&theirs, &central] {
                let table = if *other == central {
                    "tenant_database_users"
                } else {
                    "notes"
                };
                for sql in [
                    format!("SELECT * FROM `{other}`.`{table}`"),
                    format!("SELECT * FROM `{}`.`{table}`", other.to_uppercase()),
                    format!("INSERT INTO `{other}`.notes (id, body) VALUES (2, 'x')"),
                    format!("UPDATE `{other}`.`{table}` SET id = id"),
                    format!("DELETE FROM `{other}`.`{table}`"),
                    format!("USE `{other}`"),
                    format!("PREPARE s FROM 'SELECT * FROM `{other}`.`{table}`'"),
                    format!("CREATE VIEW r5_v AS SELECT * FROM `{other}`.`{table}`"),
                    format!("CREATE TABLE `{other}`.r5_t (id INT)"),
                    format!("CREATE TABLE r5_copy AS SELECT * FROM `{other}`.`{table}`"),
                    format!("RENAME TABLE notes TO `{other}`.stolen"),
                    format!("HANDLER `{other}`.`{table}` OPEN"),
                    format!("LOCK TABLES `{other}`.`{table}` READ"),
                    format!("SHOW TABLES FROM `{other}`"),
                    format!("SHOW CREATE TABLE `{other}`.`{table}`"),
                    format!("SHOW CREATE DATABASE `{other}`"),
                    format!("DROP DATABASE `{other}`"),
                    format!("ALTER DATABASE `{other}` READ ONLY = 1"),
                    format!("GRANT SELECT ON `{other}`.* TO CURRENT_USER()"),
                    format!("CREATE TRIGGER r5_tr BEFORE INSERT ON notes FOR EACH ROW \
                             INSERT INTO `{other}`.notes (id, body) VALUES (3, 'x')"),
                ] {
                    let ran = raw.query(AssertSqlSafe(sql.clone())).unprepared().await;
                    // A trigger is checked when it fires, not when it's made.
                    if sql.starts_with("CREATE TRIGGER") {
                        let fired = raw
                            .query("INSERT INTO notes (id, body) VALUES (50, 'fires')")
                            .unprepared()
                            .await;
                        let _ = raw.query("DROP TRIGGER IF EXISTS r5_tr").unprepared().await;
                        let _ = raw.query("DELETE FROM notes WHERE id = 50").unprepared().await;
                        if ran.is_ok() && fired.is_ok() {
                            reached.push(sql);
                        }
                    } else if ran.is_ok() {
                        reached.push(sql);
                    }
                }
                // Routines: made freely, refused when they run, with either kind of rights.
                for rights in ["DEFINER", "INVOKER"] {
                    let made = raw
                        .query(AssertSqlSafe(format!(
                            "CREATE PROCEDURE r5_p() SQL SECURITY {rights} \
                             SELECT * FROM `{other}`.`{table}`"
                        )))
                        .unprepared()
                        .await;
                    let called = raw.query("CALL r5_p()").unprepared().await;
                    let _ = raw.query("DROP PROCEDURE IF EXISTS r5_p").unprepared().await;
                    if made.is_ok() && called.is_ok() {
                        reached.push(format!("a {rights} procedure reading `{other}`.`{table}`"));
                    }
                }
            }
            for sql in [
                // Somebody else's rights.
                "CREATE DEFINER = 'tenancy_test'@'127.0.0.1' PROCEDURE r5_d() SELECT 1".to_owned(),
                "CREATE DEFINER = 'tenancy_test'@'127.0.0.1' VIEW r5_dv AS SELECT 1 AS one".to_owned(),
                format!("CREATE DEFINER = '{their_user}'@'%' VIEW r5_dv AS SELECT 1 AS one"),
                // The server's own tables.
                "SELECT * FROM mysql.user".to_owned(),
                "SELECT * FROM mysql.db".to_owned(),
                "SELECT * FROM performance_schema.threads".to_owned(),
                "SELECT * FROM performance_schema.events_statements_current".to_owned(),
                "SELECT * FROM performance_schema.metadata_locks".to_owned(),
                "SELECT * FROM performance_schema.user_variables_by_thread".to_owned(),
                "SELECT * FROM sys.session".to_owned(),
                // Accounts and the server.
                format!("CREATE USER '{PREFIX}u_r5_escalated'@'%'"),
                format!("ALTER USER '{their_user}'@'%' IDENTIFIED BY 'x'"),
                format!("SHOW GRANTS FOR '{their_user}'@'%'"),
                format!("DROP USER '{their_user}'@'%'"),
                "SET GLOBAL max_connections = 151".to_owned(),
                "SET PERSIST max_connections = 151".to_owned(),
                format!("CREATE DATABASE `{PREFIX}r5_escalated`"),
                "FLUSH PRIVILEGES".to_owned(),
                "SHOW BINARY LOGS".to_owned(),
            ] {
                if raw.query(AssertSqlSafe(sql.clone())).unprepared().await.is_ok() {
                    reached.push(sql);
                }
            }
            assert!(reached.is_empty(), "the server allowed: {reached:#?}");

            // What it's shown: its own database, its own sessions, its own grants.
            let schemas = column(
                &raw,
                "SELECT CAST(SCHEMA_NAME AS CHAR) AS v FROM information_schema.SCHEMATA",
            )
            .await
            .unwrap();
            assert!(schemas.contains(&mine), "{schemas:?}");
            assert!(
                schemas
                    .iter()
                    .all(|name| *name == mine || !name.starts_with(PREFIX)),
                "{schemas:?}"
            );
            for sql in [
                format!("SELECT CAST(TABLE_NAME AS CHAR) AS v FROM information_schema.TABLES WHERE TABLE_SCHEMA IN ('{theirs}', '{central}')"),
                format!("SELECT CAST(COLUMN_NAME AS CHAR) AS v FROM information_schema.COLUMNS WHERE TABLE_SCHEMA IN ('{theirs}', '{central}')"),
                format!("SELECT CAST(ID AS CHAR) AS v FROM information_schema.PROCESSLIST WHERE USER <> '{user}'"),
                format!("SELECT CAST(GRANTEE AS CHAR) AS v FROM information_schema.SCHEMA_PRIVILEGES WHERE REPLACE(TABLE_SCHEMA, '\\\\', '') <> '{mine}'"),
                "SELECT CAST(PRIVILEGE_TYPE AS CHAR) AS v FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE <> 'USAGE'".to_owned(),
                format!("SELECT CAST(USER AS CHAR) AS v FROM information_schema.USER_ATTRIBUTES WHERE USER <> '{user}'"),
            ] {
                let shown = column(&raw, &sql).await.unwrap_or_default();
                assert!(shown.is_empty(), "{sql} showed {shown:?}");
            }
            raw.close().await;

            // And the other tenant's rows are as they were.
            let other = Team(b.clone());
            let count = Box::pin(tenancy::run(&other, support::scalar("SELECT count(*)::text FROM notes")))
                .await
                .unwrap();
            assert_eq!(count, "1");
            for key in [&a, &b] {
                tenants().await.deprovision(&Team(key.clone())).await.unwrap();
            }
            let accounts = support::leftover_mysql_users(&laravel::db::connection(CENTRAL).unwrap()).await;
            assert!(
                accounts.iter().all(|(name, _)| *name != user && *name != their_user),
                "deprovisioning left an account behind: {accounts:?}"
            );
        })
        .await;
    })
    .await;
}

/// The credentials table, tampered with: a password that doesn't decrypt, a row that's gone, and
/// two tenants' rows swapped. Each fails closed: an error, never the template's user and never
/// the other tenant's database. A rotated password works beside the old one until it's
/// discarded, and a tenant provisioned before the setting was on is refused until it has a user.
#[laravel::test(app = tampered_app)]
async fn sound_mysql_tampered_credentials_fail_closed(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("sound_mysql_tampered_credentials") else {
        return;
    };
    with_database(&url, &central_name("tamper"), async {
        app.command("migrate").await.assert_successful();
        let (a, b) = (unique_key("r5ca"), unique_key("r5cb"));
        with_cleanup(&url, &[a.clone(), b.clone()], async {
            let (team_a, team_b) = (Team(a.clone()), Team(b.clone()));
            for team in [&team_a, &team_b] {
                tenants().await.provision(team).await.unwrap();
            }
            let central = laravel::db::connection(CENTRAL).unwrap();
            let connections = || async {
                // Another process, or this one after eviction: nothing registered. The command
                // forgets the tenant's connection whatever it reports.
                let _ = app.command(&format!("tenants:db-users --tenant={a}")).await;
                let _ = app.command(&format!("tenants:db-users --tenant={b}")).await;
            };
            let reach = |team: Team| async move {
                Box::pin(tenancy::run(&team, support::current_database())).await
            };
            assert!(reach(team_a.clone()).await.unwrap().ends_with(&a));

            // Swapped rows: each tenant now holds the other's user and password.
            let (user_a, _) = credentials(&a).await;
            let (user_b, _) = credentials(&b).await;
            central
                .query(
                    "UPDATE tenant_database_users x JOIN tenant_database_users y \
                     ON x.tenant_key = ? AND y.tenant_key = ? \
                     SET x.tenant_key = CONCAT('#', y.tenant_key), y.tenant_key = CONCAT('#', x.tenant_key)",
                )
                .bind(a.clone())
                .bind(b.clone())
                .statement()
                .await
                .unwrap();
            central
                .query("UPDATE tenant_database_users SET tenant_key = SUBSTRING(tenant_key, 2) WHERE tenant_key LIKE '#%'")
                .statement()
                .await
                .unwrap();
            assert_eq!(credentials(&a).await.0, user_b, "the rows are swapped");
            connections().await;
            assert!(reach(team_a.clone()).await.is_err(), "A entered as B's user");
            assert!(reach(team_b.clone()).await.is_err(), "B entered as A's user");
            // Swap back.
            for (key, user) in [(&a, &user_a), (&b, &user_b)] {
                central
                    .query("UPDATE tenant_database_users SET tenant_key = CONCAT('#', ?) WHERE username = ?")
                    .bind(key.clone())
                    .bind(user.clone())
                    .statement()
                    .await
                    .unwrap();
            }
            central
                .query("UPDATE tenant_database_users SET tenant_key = SUBSTRING(tenant_key, 2) WHERE tenant_key LIKE '#%'")
                .statement()
                .await
                .unwrap();
            connections().await;
            assert!(reach(team_a.clone()).await.unwrap().ends_with(&a));

            // A password that doesn't decrypt (as after losing the application key).
            let (_, good) = credentials(&a).await;
            let stored: Option<String> = central
                .query("SELECT password FROM tenant_database_users WHERE tenant_key = ?")
                .bind(a.clone())
                .scalar::<String>()
                .await
                .unwrap();
            central
                .query("UPDATE tenant_database_users SET password = 'not a ciphertext' WHERE tenant_key = ?")
                .bind(a.clone())
                .statement()
                .await
                .unwrap();
            connections().await;
            let error = reach(team_a.clone()).await.unwrap_err();
            assert!(
                is(&error, |error| matches!(error, TenancyError::MySqlTenantUsers { .. })),
                "{error:?}"
            );
            central
                .query("UPDATE tenant_database_users SET password = ? WHERE tenant_key = ?")
                .bind(stored.unwrap())
                .bind(a.clone())
                .statement()
                .await
                .unwrap();

            // Rotation: both passwords work until the old one is discarded.
            app.command(&format!("tenants:db-users --rotate --tenant={a}")).await.assert_successful();
            let (user, rotated) = credentials(&a).await;
            assert_ne!(rotated, good);
            let logs_in = |password: String| {
                let (url, user, database) = (url.clone(), user.clone(), tenant_database(&a));
                async move {
                    let raw = connect_as(&url, &user, &password, &database);
                    let result = raw.query("SELECT 1").scalar::<i64>().await;
                    raw.close().await;
                    result.map(|_| ()).map_err(|error| format!("{error:?}"))
                }
            };
            // The error is printed, so an intermittent failure says why.
            logs_in(good.clone()).await.expect("the old password, before discarding");
            logs_in(rotated.clone()).await.expect("the new password, before discarding");
            app.command(&format!("tenants:db-users --discard-old --tenant={a}")).await.assert_successful();
            assert!(logs_in(good).await.is_err(), "the old password still works");
            logs_in(rotated).await.expect("the new password, after discarding");
            assert!(reach(team_a.clone()).await.unwrap().ends_with(&a));

            // No row at all (a tenant from before the setting was on): refused, not the
            // template's user.
            let kept: Option<String> = central
                .query("SELECT password FROM tenant_database_users WHERE tenant_key = ?")
                .bind(a.clone())
                .scalar::<String>()
                .await
                .unwrap();
            central
                .query("DELETE FROM tenant_database_users WHERE tenant_key = ?")
                .bind(a.clone())
                .statement()
                .await
                .unwrap();
            // Forget this process's registration (the command fails, and forgets it anyway).
            let _ = app
                .command(&format!("tenants:db-users --discard-old --tenant={a}"))
                .await;
            let error = reach(team_a.clone()).await.unwrap_err();
            assert!(
                is(&error, |error| matches!(error, TenancyError::MySqlTenantUsers { .. })),
                "{error:?}"
            );
            // Put the row back so deprovisioning drops the account.
            central
                .query("INSERT INTO tenant_database_users (tenant_key, username, password, created_at) VALUES (?, ?, ?, CURRENT_TIMESTAMP)")
                .bind(a.clone())
                .bind(user)
                .bind(kept.unwrap())
                .statement()
                .await
                .unwrap();
            for team in [&team_a, &team_b] {
                tenants().await.deprovision(team).await.unwrap();
            }
        })
        .await;
    })
    .await;
}

fn listener_central() -> String {
    central_name("listen")
}

fn listener_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &listener_central()),
        |config| {
            config.tenant_database_users = driver() == TestDriver::MySql;
            config.tenant_user_prefix = format!("{PREFIX}u");
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", APP_KEY),
    ]))
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

static HEARD: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

/// **R5-8. Low. MySQL with `mysql_tenant_users`.**
///
/// The table keeps each tenant's password encrypted, and `Credentials` hides it from `Debug`.
/// But `CREATE USER … IDENTIFIED BY '<password>'` and `ALTER USER … IDENTIFIED BY '<password>'`
/// are sent as statement text, and the framework hands every statement's text to
/// `laravel::db::listen` callbacks, whose documented use is logging queries. An application
/// that logs its SQL writes every tenant's database password to its logs in the clear, at
/// provisioning and at each rotation.
#[laravel::test(app = listener_app)]
async fn r5_8_mysql_a_tenants_database_password_reaches_query_listeners(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("r5_8") else {
        return;
    };
    with_database(&url, &listener_central(), async {
        app.command("migrate").await.assert_successful();
        // What an application's query log does.
        laravel::db::listen(|query| {
            HEARD
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(query.sql.clone());
        });
        let key = unique_key("r5pw");
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            tenants().await.provision(&team).await.unwrap();
            let (_, first) = credentials(&key).await;
            app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await
                .assert_successful();
            let (_, second) = credentials(&key).await;
            tenants().await.deprovision(&team).await.unwrap();

            let heard = HEARD.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let leaked = heard
                .iter()
                .filter(|sql| sql.contains(&first) || sql.contains(&second))
                .count();
            assert_eq!(
                leaked, 0,
                "{leaked} statements given to `laravel::db::listen` carried the tenant's \
                 database password in clear text"
            );
        })
        .await;
    })
    .await;
}

fn undroppable_app() -> Application {
    users_app_on("undrop")
}

/// **R5-9. Low. MySQL with `mysql_tenant_users`.**
///
/// Deprovisioning drops the tenant's database first and its MySQL user second, and to drop the
/// user it first decrypts the stored password, which it doesn't need. When the row can't be
/// decrypted (the application key was replaced without `APP_PREVIOUS_KEYS`, or the row was
/// damaged), `Tenants::deprovision` drops the database, then fails, and the account stays on
/// the server with its grant on that database's name. MySQL keeps a grant when its database is
/// dropped, so the account can open whatever database is next created under the name.
#[laravel::test(app = undroppable_app)]
async fn r5_9_mysql_a_tenant_whose_password_cannot_be_decrypted_keeps_its_account(
    app: Application,
) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("r5_9") else {
        return;
    };
    with_database(&url, &central_name("undrop"), async {
        app.command("migrate").await.assert_successful();
        let key = unique_key("r5undrop");
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            tenants().await.provision(&team).await.unwrap();
            let (user, _) = credentials(&key).await;
            let central = laravel::db::connection(CENTRAL).unwrap();
            let ciphertext: Option<String> = central
                .query("SELECT password FROM tenant_database_users WHERE tenant_key = ?")
                .bind(key.clone())
                .scalar::<String>()
                .await
                .unwrap();
            central
                .query("UPDATE tenant_database_users SET password = 'lost with the old key' WHERE tenant_key = ?")
                .bind(key.clone())
                .statement()
                .await
                .unwrap();

            let deprovisioned = tenants().await.deprovision(&team).await;
            let database_left = laravel_rust_tenancy::database::TenantDatabaseManager::exists(
                &laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap(),
                &tenant_database(&key),
            )
            .await
            .unwrap();
            let account_left = support::leftover_mysql_users(&central)
                .await
                .iter()
                .any(|(name, _)| *name == user);

            // Clean up whatever the assertion finds: restore the row and deprovision again.
            central
                .query("UPDATE tenant_database_users SET password = ? WHERE tenant_key = ?")
                .bind(ciphertext.unwrap())
                .bind(key.clone())
                .statement()
                .await
                .unwrap();
            tenants().await.deprovision(&team).await.unwrap();

            assert!(
                deprovisioned.is_ok() && !account_left,
                "deprovisioning returned {:?}; the database {} and the MySQL account `{user}` {}",
                deprovisioned.as_ref().map(ToString::to_string).map_err(ToString::to_string),
                if database_left { "is still there" } else { "was dropped" },
                if account_left { "was left on the server, with its grant" } else { "was dropped" },
            );
        })
        .await;
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Verification of the fixes (REVIEW-5-VERIFY.md).
//
// - `fixed_*` tests are new attacks on the fixes that didn't get through. They pass.
// - `v5_*` tests assert the safe behaviour, fail today, and are ignored: V5-1 is a documented
//   limit, V5-2 a new finding.
// - `documents_*` tests record behaviour that is by design and that an operator should know.
// ---------------------------------------------------------------------------------------------

/// What a departing tenant can leave in its own marker before its row is deleted.
fn tampered_markers() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "status provisioning",
            "UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1",
        ),
        (
            "identity NULL",
            "UPDATE tenant_provisioning SET identity = NULL WHERE id = 1",
        ),
        (
            "provisioning, identity NULL",
            "UPDATE tenant_provisioning SET status = 'provisioning', identity = NULL WHERE id = 1",
        ),
        (
            "another well-formed identity",
            "UPDATE tenant_provisioning SET identity = 'ffffffffffffffffffffffffffffffff' \
             WHERE id = 1",
        ),
        (
            "an empty identity",
            "UPDATE tenant_provisioning SET identity = '' WHERE id = 1",
        ),
        ("no marker row", "DELETE FROM tenant_provisioning"),
        ("no marker table", "DROP TABLE tenant_provisioning"),
    ]
}

/// Every path that could hand the database under `key`'s name to the tenant its row describes
/// now, except `tenants:record-identity`. Returns the paths that didn't refuse, or that changed
/// the identity the row stores.
async fn adoption_gauntlet(app: &Application, key: &str) -> Vec<String> {
    let before = rows()[key].clone();
    let mut through = Vec::new();
    let mut note = |path: String, refused: bool| {
        if !refused || rows()[key] != before {
            through.push(path);
        }
    };
    note("a request".into(), read_note(&load(key)).await.is_err());
    for if_ready in [IfReady::Refuse, IfReady::Migrate] {
        let resumed = tenants()
            .await
            .resume_provisioning(&load(key), if_ready)
            .await;
        note(
            format!("resume_provisioning({if_ready:?})"),
            resumed.is_err(),
        );
    }
    note(
        "Tenants::provision".into(),
        tenants().await.provision(&load(key)).await.is_err(),
    );
    note(
        "the ProvisionTenant job".into(),
        ProvisionTenant::new(&TenantKey::parse(key).unwrap())
            .dispatch_sync()
            .await
            .is_err(),
    );
    note(
        "testing::with_tenant_database".into(),
        laravel_rust_tenancy::testing::with_tenant_database(&load(key), async {})
            .await
            .is_err(),
    );
    note(
        "testing::as_tenant".into(),
        laravel_rust_tenancy::testing::as_tenant(&load(key), async {})
            .await
            .is_err(),
    );
    for command in [
        "tenants:migrate",
        "tenants:create-database",
        "tenants:create-database --migrate",
        "tenants:mark-ready",
        "tenants:down",
        "tenants:up",
        "tenants:seed",
        "tenants:migrate-fresh --force",
        "tenants:migrate-fresh --force --seed",
    ] {
        let exit = app
            .command(&format!("{command} --tenant={key}"))
            .await
            .exit_code();
        note(command.to_owned(), exit == 1);
    }
    through
}

/// The secret note in `key`'s database, read around the package.
async fn secret_is_intact(url: &str, key: &str) -> bool {
    let direct = support::direct_connection(url, &tenant_database(key));
    let notes = direct
        .query("SELECT COUNT(*) FROM notes")
        .scalar::<i64>()
        .await
        .unwrap();
    direct.close().await;
    notes == Some(1)
}

/// R5-1 and R5-2 again, with seven markers instead of two. Whatever the previous owner left in
/// its marker, the tenant that takes its key gets the database through nothing: not with no
/// identity on its row, and not with an identity of its own that the marker doesn't carry (what
/// a run that stopped after storing one leaves). Nothing is stored, and the old data is neither
/// read, migrated, seeded nor dropped.
#[laravel::test(app = identity_app)]
async fn fixed_no_marker_gets_an_orphan_adopted(app: Application) {
    let Some(url) = database_url("fixed_no_marker_gets_an_orphan_adopted") else {
        return;
    };
    for (index, (marker, tamper)) in tampered_markers().into_iter().enumerate() {
        let key = unique_key(&format!("v5m{index}"));
        rows().insert(key.clone(), None);
        with_cleanup(&url, std::slice::from_ref(&key), async {
            provision_with_a_secret(&key).await;
            Box::pin(tenancy::run(&load(&key), async {
                execute(tamper).await;
            }))
            .await
            .unwrap();
            orphan_then_take_the_key(&key);

            let through = adoption_gauntlet(&app, &key).await;
            assert!(
                through.is_empty(),
                "marker `{marker}`, no identity stored: {through:?}"
            );
            rows().insert(
                key.clone(),
                Some("0123456789abcdef0123456789abcdef".to_owned()),
            );
            let through = adoption_gauntlet(&app, &key).await;
            assert!(
                through.is_empty(),
                "marker `{marker}`, another identity stored: {through:?}"
            );
            assert!(secret_is_intact(&url, &key).await, "marker `{marker}`");
        })
        .await;
        rows().remove(&key);
    }
}

/// The three places a provisioning run can stop, by the state each leaves.
///
/// - Identity stored, database not created: provisioning again makes the database under a new
///   identity. Nobody else can use the window: a database someone makes under the name can't
///   carry an identity that was never written anywhere but the row.
/// - Database created, marker not written: refused on every path, with the stored identity or
///   without. The tenant finishes by deprovisioning and provisioning again.
/// - Marker written, not ready: the tenant's own run resumes and finishes; requests are refused
///   until it does.
#[laravel::test(app = identity_app)]
async fn fixed_a_run_that_stops_part_way_is_finished_only_by_its_own_tenant(app: Application) {
    let Some(url) = database_url("fixed_a_run_that_stops_part_way") else {
        return;
    };
    let (a, b, c) = (unique_key("v5ca"), unique_key("v5cb"), unique_key("v5cc"));
    with_cleanup(&url, &[a.clone(), b.clone(), c.clone()], async {
        // Stopped after storing the identity.
        let left = "0123456789abcdef0123456789abcdef".to_owned();
        rows().insert(a.clone(), Some(left.clone()));
        assert!(read_note(&load(&a)).await.is_err());
        tenants().await.provision(&load(&a)).await.unwrap();
        let stored = rows()[&a].clone();
        assert!(stored.is_some() && stored != Some(left));
        assert_eq!(read_note(&load(&a)).await.unwrap(), None);

        // Stopped after creating the database: no marker row.
        rows().insert(b.clone(), None);
        provision_with_a_secret(&b).await;
        let direct = support::direct_connection(&url, &tenant_database(&b));
        direct
            .query("DELETE FROM tenant_provisioning")
            .statement()
            .await
            .unwrap();
        direct.close().await;
        // Forget this process's registration, as another process would have none.
        let stored = rows()[&b].clone();
        rows().insert(b.clone(), None);
        let through = adoption_gauntlet(&app, &b).await;
        assert!(
            through.is_empty(),
            "no marker row, nothing stored: {through:?}"
        );
        rows().insert(b.clone(), stored.clone());
        let through = adoption_gauntlet(&app, &b).await;
        assert!(
            through.is_empty(),
            "no marker row, its identity stored: {through:?}"
        );
        // Without a marker the database can't be shown to be the tenant's, so a deprovision
        // refuses it and changes nothing (R8-2); it's dropped by hand, as the known limits say,
        // and the deprovision then clears the identity.
        let refused = tenants()
            .await
            .deprovision(&load(&b))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("refusing to touch"), "{refused}");
        assert_eq!(
            rows()[&b],
            stored,
            "the refused deprovision changed the row"
        );
        laravel_rust_tenancy::database::TenantDatabaseManager::drop(
            &laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap(),
            &tenant_database(&b),
        )
        .await
        .unwrap();
        assert!(
            !tenants()
                .await
                .deprovision(&load(&b))
                .await
                .unwrap()
                .dropped
        );
        tenants().await.provision(&load(&b)).await.unwrap();
        assert_eq!(read_note(&load(&b)).await.unwrap(), None);

        // Stopped after writing the marker: `provisioning`, with the stored identity.
        rows().insert(c.clone(), None);
        provision_with_a_secret(&c).await;
        let direct = support::direct_connection(&url, &tenant_database(&c));
        direct
            .query("UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1")
            .statement()
            .await
            .unwrap();
        direct.close().await;
        let stored = rows()[&c].clone();
        // Somebody else's row for the key: refused. (Also forgets this process's registration.)
        rows().insert(c.clone(), None);
        let through = adoption_gauntlet(&app, &c).await;
        assert!(
            through.is_empty(),
            "provisioning, nothing stored: {through:?}"
        );
        rows().insert(c.clone(), stored);
        let unready = read_note(&load(&c)).await.unwrap_err();
        assert!(
            is(&unready, |error| matches!(
                error,
                TenancyError::TenantNotReady { .. }
            )),
            "{unready:?}"
        );
        tenants()
            .await
            .resume_provisioning(&load(&c), IfReady::Refuse)
            .await
            .unwrap();
        assert_eq!(read_note(&load(&c)).await.unwrap().as_deref(), Some(SECRET));
    })
    .await;
    for key in [a, b, c] {
        rows().remove(&key);
    }
}

/// `tenants:record-identity` is the one path that adopts, and it adopts whatever is ready: an
/// orphan nobody touched, and an orphan whose marker lost its identity (R5-2's database). It
/// refuses a marker that says `provisioning` (R5-1's database).
///
/// Fixed after the verification: it now says which it did, recording the identity the marker
/// carried or writing a new one (with the caution that this is expected only once, after
/// upgrading), and `--dry-run` prints the same plan for each tenant and changes nothing: not the
/// marker, not the row.
#[laravel::test(app = identity_app)]
async fn fixed_record_identity_says_what_it_adopts_and_dry_run_changes_nothing(app: Application) {
    let Some(url) = database_url("documents_record_identity_adopts") else {
        return;
    };
    let keys = [unique_key("v5ra"), unique_key("v5rb"), unique_key("v5rc")];
    let tamper = [
        None,
        Some("UPDATE tenant_provisioning SET identity = NULL WHERE id = 1"),
        Some("UPDATE tenant_provisioning SET status = 'provisioning' WHERE id = 1"),
    ];
    with_cleanup(&url, &keys, async {
        let mut said = Vec::new();
        for (key, tamper) in keys.iter().zip(tamper) {
            rows().insert(key.clone(), None);
            provision_with_a_secret(key).await;
            if let Some(sql) = tamper {
                Box::pin(tenancy::run(&load(key), async {
                    execute(sql).await;
                }))
                .await
                .unwrap();
            }
            orphan_then_take_the_key(key);
            assert!(read_note(&load(key)).await.is_err());

            // The dry run changes nothing: the row stores no identity, the tenant is still
            // refused, and (below) the real run still finds the marker as it was.
            let planned = app
                .command(&format!("tenants:record-identity --tenant={key} --dry-run"))
                .await;
            assert_eq!(rows()[key], None, "the dry run stored an identity");
            assert!(read_note(&load(key)).await.is_err());

            let recorded = app
                .command(&format!("tenants:record-identity --tenant={key}"))
                .await;
            said.push((
                planned.exit_code(),
                format!("{}{}", planned.output(), planned.error_output())
                    .replace(key.as_str(), "KEY"),
                recorded.exit_code(),
                format!("{}{}", recorded.output(), recorded.error_output())
                    .replace(key.as_str(), "KEY"),
                read_note(&load(key)).await.ok().flatten(),
            ));
        }
        // An orphan whose marker carried an identity: adopted, and it says so.
        let (planned, plan, done, did, note) = &said[0];
        assert_eq!((*planned, *done), (0, 0), "{said:?}");
        assert!(
            plan.contains("would record the identity") && plan.contains("already carries"),
            "{plan}"
        );
        assert!(plan.contains("Nothing was changed"), "{plan}");
        assert!(
            did.contains("recorded the identity") && did.contains("already carried"),
            "{did}"
        );
        assert_eq!(note.as_deref(), Some(SECRET));
        // An orphan whose marker lost its identity: adopted with a new one, with the caution. The
        // real run found no identity, so the dry run wrote none.
        let (planned, plan, done, did, note) = &said[1];
        assert_eq!((*planned, *done), (0, 0), "{said:?}");
        assert!(
            plan.contains("would write a new identity") && plan.contains("no identity"),
            "{plan}"
        );
        assert!(
            did.contains("wrote a new identity")
                && did.contains("check the database is this tenant's"),
            "{did}"
        );
        assert_eq!(note.as_deref(), Some(SECRET));
        // A marker that says `provisioning`: refused, and the dry run says so and why.
        let (planned, plan, done, did, note) = &said[2];
        assert_eq!((*planned, *done), (1, 1), "{said:?}");
        assert!(
            plan.contains("would refuse") && plan.contains("isn't ready"),
            "{plan}"
        );
        assert!(
            did.contains("failed") && did.contains("isn't ready"),
            "{did}"
        );
        assert_eq!(note, &None);
    })
    .await;
    for key in keys {
        rows().remove(&key);
    }
}

/// One store of one key's identity, held until it's released.
struct Gate {
    key: String,
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

static GATE: LazyLock<Mutex<Option<Gate>>> = LazyLock::new(Mutex::default);

/// `Shops`, with a store that can be made slow: a finder whose central write waits (a lock, a
/// slow network, a pool with no free connection).
struct SlowShops;

impl TenantFinder for SlowShops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Shops.find(key).await
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        let gate = {
            let mut gate = GATE.lock().unwrap_or_else(PoisonError::into_inner);
            if gate.as_ref().is_some_and(|gate| gate.key == key.as_str()) {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        Shops.store_database_identity(key, expected, identity).await
    }
}

fn slow_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(SlowShops));
            app.instance(TenantMigrations::new().add(
                "2026_12_04_000001_create_notes",
                tenant_migration!(create_notes),
            ));
        })
        .create()
}

/// **V5-1. Low; fixed by the compare-and-set identity store. Every driver, database-per-tenant
/// mode, tenants that track identities.**
///
/// The identity is stored on the row before the database is created, by a plain write, and a
/// run that loses the race to create the database leaves the row as it is. Two runs for one
/// tenant (a `ProvisionTenant` job delivered twice, a signup retried) can interleave so that the
/// loser's write lands last: both see no database, the winner stores its identity, creates the
/// database, writes its marker and stores its identity again, and then the loser's delayed store
/// arrives, before its own `CREATE DATABASE` fails. The row then holds an identity no database
/// carries. The tenant is provisioned and ready, and is refused with `DatabaseIdentityMismatch`
/// on every path, `tenants:record-identity` included, until someone edits the row by hand or
/// drops the new database and provisions again.
///
/// It fails closed (nobody else gets in), and the window is narrow: the loser's store has to
/// take longer than the winner's whole create-and-mark. Here the loser's store is held open to
/// make the order certain.
///
/// Fixed: the identity is stored by compare-and-set against what the run loaded. The loser's
/// delayed store finds the winner's identity on the row, writes nothing, and the loser fails
/// with `IdentityConflict` before creating anything.
///
/// Since the drop lock the two don't interleave at all: the second waits until the first has
/// stored its identity and marked its database, and then finds the database there.
#[laravel::test(app = slow_app)]
async fn v5_1_two_provisioning_runs_leave_a_tenant_refused_by_its_own_identity(app: Application) {
    let Some(url) = database_url("v5_1") else {
        return;
    };
    let key = unique_key("v5race");
    rows().insert(key.clone(), None);
    with_cleanup(&url, std::slice::from_ref(&key), async {
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        *GATE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Gate {
            key: key.clone(),
            entered: std::sync::Arc::clone(&entered),
            release: std::sync::Arc::clone(&release),
        });
        // The first run sees no database and starts to store its identity: held there. The second
        // starts meanwhile, and must not get past it.
        let slow = Box::pin(async { tenants().await.provision(&load(&key)).await });
        let fast = Box::pin(async {
            entered.notified().await;
            let shop = load(&key);
            let mut provisioning = Box::pin(async { tenants().await.provision(&shop).await });
            let wait = std::time::Duration::from_millis(300);
            let early = tokio::time::timeout(wait, &mut provisioning).await;
            release.notify_one();
            assert!(early.is_err(), "the second run didn't wait: {early:?}");
            provisioning.await
        });
        let (slow, fast) = futures_util::future::join(slow, fast).await;
        let read = read_note(&load(&key)).await;
        let recorded = app
            .command(&format!("tenants:record-identity --tenant={key}"))
            .await
            .exit_code();
        let lost = fast
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<TenancyError>().cloned());
        let won = slow.is_ok();
        assert!(
            read.is_ok(),
            "the run that created the database returned {:?} and the one that lost returned \
             {:?}; the tenant's requests now get: {:?} (`tenants:record-identity` exits {recorded})",
            slow.map(|_| "ready").map_err(|error| error.to_string()),
            fast.map(|_| "ready").map_err(|error| error.to_string()),
            read.map_err(|error| error.to_string()),
        );
        assert!(
            matches!(lost, Some(TenancyError::DatabaseExists { .. })),
            "the run that lost should fail with DatabaseExists, got {lost:?}"
        );
        assert!(won, "the run that created the database should succeed");
    })
    .await;
    rows().remove(&key);
}

fn hosts_app() -> Application {
    web_app("hosts")
}

/// The collation of `table.column` on the central connection, as the server reports it.
async fn collation_of(table: &str, column: &str) -> Option<String> {
    let central = laravel::db::connection(CENTRAL).unwrap();
    let sql = match driver() {
        TestDriver::Sqlite => return None,
        TestDriver::MySql => format!(
            "SELECT CAST(COLLATION_NAME AS CHAR) AS v FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' AND COLUMN_NAME = '{column}'"
        ),
        TestDriver::Postgres => format!(
            "SELECT collation_name::text AS v FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = '{table}' \
             AND column_name = '{column}'"
        ),
    };
    self::column(&central, &sql).await.unwrap().pop()
}

/// A domains row written around `attach`, as raw SQL or an older release would.
async fn plant_domain(domain: &str, key: &str) -> laravel::Result<TenantDomain> {
    let (domain, key) = (domain.to_owned(), key.to_owned());
    Box::pin(tenancy::central(async move {
        TenantDomain::create().domain(domain).tenant_key(key).await
    }))
    .await
}

/// R5-7 at attach and at lookup: every spelling of one host (case, a trailing dot, a port,
/// padding) is one row and one tenant; nothing that isn't an ASCII host name is attached; and a
/// row planted around `attach` with any of those strings resolves for nobody and takes nothing
/// from the tenant that owns the real host. The column compares bytes on MySQL and PostgreSQL,
/// and kept its unique index.
#[laravel::test(app = hosts_app)]
async fn fixed_one_host_is_one_tenant_however_it_is_spelled(app: Application) {
    let Some(url) = database_url("fixed_one_host_is_one_tenant") else {
        return;
    };
    with_database(&url, &central_name("hosts"), async {
        app.command("migrate").await.assert_successful();
        let (owner, other) = (unique_key("v5own"), unique_key("v5oth"));
        TenantRecord::register(&owner, "Owner").await.unwrap();
        TenantRecord::register(&other, "Other").await.unwrap();
        let pid = std::process::id();
        let real = format!("acme-{pid}.test");

        match driver() {
            TestDriver::MySql => assert_eq!(
                collation_of("tenant_domains", "domain").await.as_deref(),
                Some("utf8mb4_bin")
            ),
            TestDriver::Postgres => assert_eq!(
                collation_of("tenant_domains", "domain").await.as_deref(),
                Some("C")
            ),
            TestDriver::Sqlite => {}
        }

        let attached = TenantDomain::attach(&format!(" ACME-{pid}.Test.:8443 "), &owner)
            .await
            .unwrap();
        assert_eq!(attached.domain, real);
        let spellings = [
            real.clone(),
            real.to_uppercase(),
            format!("{real}."),
            format!("{real}:443"),
            format!("Acme-{pid}.TEST.:8080"),
            format!("  {real}\t"),
        ];
        for spelling in &spellings {
            assert_eq!(
                default_tenant::find_domain(spelling.clone()).await.unwrap(),
                Some(owner.clone()),
                "{spelling:?}"
            );
            assert!(
                TenantDomain::attach(spelling, &other).await.is_err(),
                "{spelling:?} was attached a second time"
            );
        }

        // Not host names: refused at attach, and resolved for nobody when planted.
        let not_hosts = [
            format!("àcmé-{pid}.test"),
            format!("acme-{pid}.test\u{200b}"),
            format!("\u{ff41}cme-{pid}.test"),
            format!("acme-{pid}\u{3002}test"),
            format!("\u{212a}cme-{pid}.test"),
            format!("ACME-{pid}.TEST"),
            format!("acme_{pid}.test"),
            format!("acme-{pid}.test/"),
            format!("acme-{pid}.test:80."),
            format!("user@acme-{pid}.test"),
            format!("%61cme-{pid}.test"),
            format!("a cme-{pid}.test"),
            "[::1]".to_owned(),
        ];
        for host in &not_hosts {
            // (The upper-case spelling is attachable: it's the real host, which is taken.)
            assert!(
                TenantDomain::attach(host, &other).await.is_err(),
                "{host:?} was attached"
            );
            plant_domain(host, &other).await.unwrap();
        }
        for host in &not_hosts {
            let found = default_tenant::find_domain(host.clone()).await.unwrap();
            assert!(
                found.is_none() || found.as_deref() == Some(owner.as_str()),
                "{host:?} resolves to {found:?}"
            );
        }
        for spelling in &spellings {
            assert_eq!(
                default_tenant::find_domain(spelling.clone()).await.unwrap(),
                Some(owner.clone()),
                "{spelling:?}, after planting"
            );
        }
        // The unique index is still there.
        assert!(plant_domain(&real, &other).await.is_err());

        // An internationalised domain goes in as punycode, and only that form resolves.
        let puny = format!("xn--cm-fmay{pid}.test");
        TenantDomain::attach(&puny, &other).await.unwrap();
        assert_eq!(
            default_tenant::find_domain(puny.to_uppercase())
                .await
                .unwrap(),
            Some(other.clone())
        );

        // Another tenant's subdomain of a central domain, in any spelling.
        for spelling in [
            format!("{owner}.saas.test"),
            format!("{}.SAAS.test.", owner.to_uppercase()),
            format!("{owner}.saas.test:8443"),
        ] {
            assert!(
                TenantDomain::attach(&spelling, &other).await.is_err(),
                "{spelling:?} was attached by another tenant"
            );
        }
    })
    .await;
}

/// What `attach` still stores that isn't a host anyone can reach: a trailing dot left after one
/// is stripped, and empty labels. None of them resolves for a real host, so nothing is taken
/// from anyone; they're rows a stricter check would refuse.
#[laravel::test(app = odd_hosts_app)]
async fn documents_attach_stores_hosts_with_empty_labels(app: Application) {
    let Some(url) = database_url("documents_attach_stores_hosts_with_empty_labels") else {
        return;
    };
    with_database(&url, &central_name("oddhosts"), async {
        app.command("migrate").await.assert_successful();
        let (owner, other) = (unique_key("v5oo"), unique_key("v5ot"));
        TenantRecord::register(&owner, "Owner").await.unwrap();
        TenantRecord::register(&other, "Other").await.unwrap();
        let pid = std::process::id();
        let real = format!("dots-{pid}.test");
        TenantDomain::attach(&real, &owner).await.unwrap();

        let mut stored = Vec::new();
        for odd in [
            format!("{real}.."),
            format!("dots-{pid}..test"),
            format!(".{real}"),
            format!("-{real}"),
            format!("{owner}.saas.test.."),
            "saas.test..".to_owned(),
        ] {
            if let Ok(row) = TenantDomain::attach(&odd, &other).await {
                stored.push((odd, row.domain));
            }
        }
        // The real host, and the owner's subdomain, still resolve as before.
        assert_eq!(
            default_tenant::find_domain(real.clone()).await.unwrap(),
            Some(owner.clone())
        );
        assert_eq!(
            default_tenant::find_domain(format!("{owner}.saas.test"))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            default_tenant::find_domain("saas.test".to_owned())
                .await
                .unwrap(),
            None
        );
        let rows: Vec<&str> = stored.iter().map(|(_, row)| row.as_str()).collect();
        assert!(
            !rows.contains(&"saas.test.") && rows.contains(&format!("{real}.").as_str()),
            "what `attach` stores changed: update REVIEW-5-VERIFY.md ({stored:?})"
        );
    })
    .await;
}

fn odd_hosts_app() -> Application {
    web_app("oddhosts")
}

fn loose_app() -> Application {
    web_app("loose")
}

/// R5-7 on a schema that still compares loosely (an application that skipped the new migration,
/// or its own table): `find_domain` checks the row it's given, so the look-alike row resolves
/// for nobody. MySQL only; the other drivers have no such collation here.
#[laravel::test(app = loose_app)]
async fn fixed_mysql_a_loose_collation_resolves_no_lookalike(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("fixed_mysql_a_loose_collation") else {
        return;
    };
    with_database(&url, &central_name("loose"), async {
        app.command("migrate").await.assert_successful();
        let (attacker, victim) = (unique_key("v5la"), unique_key("v5lv"));
        TenantRecord::register(&attacker, "Attacker").await.unwrap();
        TenantRecord::register(&victim, "Victim").await.unwrap();
        let central = laravel::db::connection(CENTRAL).unwrap();
        central
            .query(
                "ALTER TABLE tenant_domains MODIFY domain VARCHAR(255) \
                 COLLATE utf8mb4_0900_ai_ci NOT NULL",
            )
            .unprepared()
            .await
            .unwrap();
        let pid = std::process::id();
        let (lookalike, real) = (format!("àcmé-{pid}.test"), format!("acme-{pid}.test"));
        plant_domain(&lookalike, &attacker).await.unwrap();
        // The database says the two are equal.
        let equal = central
            .query("SELECT COUNT(*) FROM tenant_domains WHERE domain = ?")
            .bind(real.clone())
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(equal, Some(1));
        for spelling in [real.clone(), real.to_uppercase(), lookalike.clone()] {
            assert_eq!(
                default_tenant::find_domain(spelling.clone()).await.unwrap(),
                None,
                "{spelling:?}"
            );
        }
    })
    .await;
}

fn lax_finder() -> impl TenantFinder<Tenant = Team> {
    // Answers `KEY-x` with tenant `KEY`, as a lookup under a loose collation would.
    find_with(|key: TenantKey| async move {
        Ok(Some(Team(key.as_str().trim_end_matches("-x").to_owned())))
    })
}

fn lax_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            app.instance(Tenants::new(lax_finder()));
            app.instance(TenantMigrations::new().add(
                "2026_12_04_000001_create_notes",
                tenant_migration!(create_notes),
            ));
            app.instance(TenantSeeders::new().add("mark", seed_mark));
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), lax_finder()))
                    .group(|route| {
                        route.get("/hello", || async { tenancy::require_key() });
                    });
            });
        })
        .create()
}

/// The `FinderReturnedOtherTenant` check, on the lookups the fix's own test doesn't reach: a
/// finder that answers one key with another tenant is refused by the provisioning job and by
/// every console command that takes `--tenant`, as it is by requests, and nothing is created
/// under either key.
#[laravel::test(app = lax_app)]
async fn fixed_a_finder_that_answers_with_another_tenant_runs_nothing(app: Application) {
    let Some(url) = database_url("fixed_a_finder_that_answers_with_another_tenant") else {
        return;
    };
    let real = unique_key("v5lax");
    let asked = format!("{real}-x");
    with_cleanup(&url, &[real.clone(), asked.clone()], async {
        let other = |error: &laravel::Error| {
            is(error, |error| {
                matches!(error, TenancyError::FinderReturnedOtherTenant { .. })
            })
        };
        let job = ProvisionTenant::new(&TenantKey::parse(&asked).unwrap())
            .dispatch_sync()
            .await
            .unwrap_err();
        assert!(other(&job), "{job:?}");
        hello(&app, &asked).await.assert_status(500);
        for command in [
            "tenants:migrate",
            "tenants:create-database",
            "tenants:create-database --migrate",
            "tenants:mark-ready",
            "tenants:record-identity",
            "tenants:down",
            "tenants:up",
            "tenants:seed",
            "tenants:migrate-fresh --force",
            "tenants:drop-database --force",
        ] {
            app.command(&format!("{command} --tenant={asked}"))
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("the tenant finder returned tenant");
        }
        let manager = laravel_rust_tenancy::database::AnyDatabaseManager::from_config().unwrap();
        for key in [&real, &asked] {
            assert!(
                !laravel_rust_tenancy::database::TenantDatabaseManager::exists(
                    &manager,
                    &tenant_database(key)
                )
                .await
                .unwrap(),
                "a database was created for {key}"
            );
        }
    })
    .await;
}

fn generated_app() -> Application {
    users_app_on("genpw")
}

static SEEN: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn seen_containing(secrets: &[String]) -> Vec<String> {
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|line| secrets.iter().any(|secret| line.contains(secret.as_str())))
        .map(|line| line.chars().take(60).collect())
        .collect()
}

/// A password as `with_credentials` should put it in a URL, to look for in errors.
fn percent(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// R5-8, the generated passwords, end to end on a real server.
///
/// - The server's result set is the only place a new password appears: a listener and a
///   before-executing hook, given every statement's text and bindings on every connection, never
///   see one, at create, at rotation, or when a rotation fails after the server changed the
///   password. Nor do the commands print one.
/// - A rotation that fails between the `ALTER USER` and storing the password leaves the tenant
///   working on the password it has stored.
/// - A password made of every printable ASCII character, `%4f` and `%00` included, reaches the
///   server exactly: the tenant connects with it through the package's URL.
/// - When the tenant can't connect (a locked account, a wrong password), the error carries no
///   password, encoded or not, and no URL.
/// - Three hundred passwords from this server's generator: all printable ASCII.
#[laravel::test(app = generated_app)]
async fn fixed_mysql_generated_passwords_reach_only_the_credentials_table(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("fixed_mysql_generated_passwords") else {
        return;
    };
    with_database(&url, &central_name("genpw"), async {
        app.command("migrate").await.assert_successful();
        let record = |query: &laravel::db::QueryInfo| {
            SEEN.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("{} {:?}", query.sql, query.bindings));
        };
        laravel::db::listen(record);
        laravel::db::manager().before_executing(move |query| {
            record(query);
            Ok(())
        });
        let key = unique_key("v5gen");
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let central = laravel::db::connection(CENTRAL).unwrap();
            let forget = || async {
                // Forgets this process's registration, whatever it reports.
                let _ = app
                    .command(&format!("tenants:db-users --tenant={key}"))
                    .await;
            };
            let reach =
                || async { Box::pin(tenancy::run(&team, support::current_database())).await };
            let mut secrets = Vec::new();
            let mut printed = String::new();

            tenants().await.provision(&team).await.unwrap();
            let (user, first) = credentials(&key).await;
            secrets.push(first.clone());
            let rotated = app
                .command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await;
            rotated.assert_successful();
            printed.push_str(rotated.output());
            let (_, second) = credentials(&key).await;
            secrets.push(second.clone());
            assert_ne!(first, second);

            // A rotation that fails after the server changed the password.
            central
                .query(
                    "CREATE TRIGGER v5_no_update BEFORE UPDATE ON tenant_database_users \
                     FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'v5: not stored'",
                )
                .unprepared()
                .await
                .unwrap();
            let failed = app
                .command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await;
            central
                .query("DROP TRIGGER v5_no_update")
                .unprepared()
                .await
                .unwrap();
            failed.assert_exit_code(1);
            printed.push_str(failed.output());
            printed.push_str(failed.error_output());
            assert_eq!(
                credentials(&key).await.1,
                second,
                "the row kept what it had"
            );
            forget().await;
            assert!(
                reach().await.unwrap().ends_with(&key),
                "locked out by a failed rotation"
            );

            // The listing prints no password either.
            let listed = app
                .command(&format!("tenants:db-users --tenant={key}"))
                .await;
            listed.assert_successful();
            printed.push_str(listed.output());

            // Every printable ASCII character, through the package's URL.
            let mut nasty: String = (0x20_u8..0x7f).map(char::from).collect();
            nasty.push_str("%4f%00%2F+%");
            let literal = nasty.replace('\\', "\\\\").replace('\'', "''");
            let account = format!("'{user}'@'%'");
            central
                .query(AssertSqlSafe(format!(
                    "ALTER USER {account} IDENTIFIED BY '{literal}'"
                )))
                .unprepared()
                .await
                .unwrap();
            central
                .query("UPDATE tenant_database_users SET password = ? WHERE tenant_key = ?")
                .bind(laravel::crypt::encrypt_string(&nasty).unwrap())
                .bind(key.clone())
                .statement()
                .await
                .unwrap();
            forget().await;
            assert!(
                reach().await.is_ok_and(|database| database.ends_with(&key)),
                "a password of every printable ASCII character didn't survive the URL"
            );

            // Errors when the tenant can't connect: no password, no URL.
            let mut errors = Vec::new();
            central
                .query(AssertSqlSafe(format!("ALTER USER {account} ACCOUNT LOCK")))
                .unprepared()
                .await
                .unwrap();
            forget().await;
            errors.push(reach().await.unwrap_err());
            central
                .query(AssertSqlSafe(format!(
                    "ALTER USER {account} IDENTIFIED BY 'v5-not-the-stored-one' ACCOUNT UNLOCK"
                )))
                .unprepared()
                .await
                .unwrap();
            forget().await;
            errors.push(reach().await.unwrap_err());
            for error in &errors {
                let text = format!("{error} | {error:?} | {error:#?}");
                for secret in [nasty.clone(), percent(&nasty), "mysql://".to_owned()] {
                    assert!(
                        !text.contains(&secret),
                        "an error carries {secret:?}: {text}"
                    );
                }
            }

            // What this server's generator makes.
            let mut alphabet = std::collections::BTreeSet::new();
            let mut shortest = usize::MAX;
            for _ in 0..300 {
                let rows = central
                    .query(AssertSqlSafe(format!(
                        "ALTER USER {account} IDENTIFIED BY RANDOM PASSWORD"
                    )))
                    .select()
                    .await
                    .unwrap();
                let generated: String = rows[0].try_get("generated password").unwrap();
                shortest = shortest.min(generated.len());
                alphabet.extend(generated.chars());
            }
            assert!(
                alphabet.iter().all(char::is_ascii_graphic) && shortest >= 20,
                "the generator made {alphabet:?}, as short as {shortest}"
            );
            println!(
                "generated passwords use {} characters: {}",
                alphabet.len(),
                alphabet.iter().collect::<String>()
            );

            // The row no longer holds the account's password: give both a known one. (Not a
            // rotation: see V5-2 for what a third and fourth rotation in one process do.)
            let known = "v5-Known-Password-0123456789";
            central
                .query(AssertSqlSafe(format!(
                    "ALTER USER {account} IDENTIFIED BY '{known}'"
                )))
                .unprepared()
                .await
                .unwrap();
            central
                .query("UPDATE tenant_database_users SET password = ? WHERE tenant_key = ?")
                .bind(laravel::crypt::encrypt_string(known).unwrap())
                .bind(key.clone())
                .statement()
                .await
                .unwrap();
            forget().await;
            assert!(reach().await.unwrap().ends_with(&key));
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert!(
                report.dropped && report.mysql_user_left.is_none(),
                "{report}"
            );
            assert!(
                support::leftover_mysql_users(&central)
                    .await
                    .iter()
                    .all(|(name, _)| *name != user)
            );

            let leaked = seen_containing(&secrets);
            assert!(
                leaked.is_empty(),
                "a listener or hook was given a password: {leaked:?}"
            );
            for secret in &secrets {
                assert!(
                    !printed.contains(secret.as_str()),
                    "a command printed a password"
                );
            }
        })
        .await;
    })
    .await;
}

fn central_mint_app() -> Application {
    web_app("mint2")
}

/// R5-6: `Impersonation::create` is refused in a tenant's scope whichever tenant the token is
/// for, its own included. The way out is the documented one, `tenancy::central`, which code
/// running as a tenant has to call by name: the check stops a mistake, and is no boundary
/// against the application's own code (nothing in one process could be).
#[laravel::test(app = central_mint_app)]
async fn documents_impersonation_is_minted_only_where_code_says_central(app: Application) {
    let Some(url) = database_url("documents_impersonation_is_minted") else {
        return;
    };
    with_database(&url, &central_name("mint2"), async {
        app.command("migrate").await.assert_successful();
        with_tenants(&url, &["v5ma", "v5mb"], |teams| async move {
            let (a, b) = (teams[0].clone(), teams[1].clone());
            for target in [a.clone(), b.clone()] {
                let refused = Box::pin(tenancy::run(&a, async move {
                    Impersonation::new::<User>(&target, 1)
                        .started_by("tenant a's code")
                        .create()
                        .await
                }))
                .await
                .unwrap()
                .unwrap_err();
                assert!(
                    is(&refused, |error| matches!(
                        error,
                        TenancyError::ImpersonationInTenantScope { .. }
                    )),
                    "{refused:?}"
                );
            }
            let target = b.clone();
            let minted = Box::pin(tenancy::run(&a, async move {
                Box::pin(tenancy::central(async move {
                    Impersonation::new::<User>(&target, 1)
                        .started_by("tenant a's code, saying central")
                        .create()
                        .await
                }))
                .await
            }))
            .await
            .unwrap();
            assert!(
                minted.is_ok(),
                "update REVIEW-5-VERIFY.md: {:?}",
                minted.err()
            );
        })
        .await;
    })
    .await;
}

/// R5-5, more spellings: a primary domain that is another tenant's subdomain or a central
/// domain is refused with a port, a trailing dot or capitals; a key that is a central domain's
/// first label gets no URL; and a tenant's own subdomain as its primary domain is fine.
#[laravel::test(app = urls_app)]
async fn fixed_tenant_urls_stay_on_the_tenants_hosts_in_every_spelling(_app: Application) {
    for domain in [
        "globex.saas.test",
        "GLOBEX.SAAS.TEST",
        "globex.saas.test.",
        "globex.saas.test:8443",
        "deep.globex.saas.test",
        "globex.portal.saas.test",
        "portal.saas.test",
        "Portal.Saas.Test.",
        "saas.test",
    ] {
        let site = Site {
            key: "acme",
            domain: Some(domain),
        };
        let origin = urls::origin(&site);
        assert!(origin.is_err(), "{domain:?} gave {origin:?}");
    }
    assert!(
        urls::origin(&Site {
            key: "portal",
            domain: None
        })
        .is_err()
    );
    assert!(
        urls::origin(&Site {
            key: "portal",
            domain: Some("portal.saas.test")
        })
        .is_err()
    );
    assert_eq!(
        urls::origin(&Site {
            key: "acme",
            domain: Some("Acme.Saas.Test.")
        })
        .unwrap(),
        "https://acme.saas.test"
    );
    assert_eq!(
        urls::origin(&Site {
            key: "acme",
            domain: Some("shop.acme.example")
        })
        .unwrap(),
        "https://shop.acme.example"
    );
}

fn rotations_app() -> Application {
    users_app_on("rotate")
}

fn ten_tenants_app() -> Application {
    users_app_on("ten")
}

fn failed_rotation_app() -> Application {
    users_app_on("rotfail")
}

/// Whether `user` logs in to `database` with `password` on a connection of its own. The password
/// is percent-encoded as the package encodes it, so a generated one with `%` survives the URL.
async fn logs_in(url: &str, user: &str, password: &str, database: &str) -> bool {
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(user).unwrap();
    parsed.set_password(Some(&percent(password))).unwrap();
    let raw = laravel::db::manager()
        .connect(ConnectionConfig::new(parsed.to_string()))
        .unwrap();
    let ok = raw.query("SELECT 1").scalar::<i64>().await.is_ok();
    raw.close().await;
    ok
}

/// **V5-2, fixed.** Account statements are sent as text on a connection of their own, so none
/// is executed again from a cached prepared statement, and a new password is logged in with
/// before it's stored.
///
/// The finding as reported (MySQL 9.7.4): rotating one tenant a third time in one process stored
/// a password the account didn't accept, and a fourth left the account with an **empty
/// password**. Here one tenant is rotated ten times in one process, through the command and
/// through the function the command calls, and after each the stored password logs in, an empty
/// one doesn't, and so does `--discard-old`.
#[laravel::test(app = rotations_app)]
async fn v5_2_mysql_rotating_again_in_one_process_leaves_an_account_without_a_password(
    app: Application,
) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("v5_2") else {
        return;
    };
    with_database(&url, &central_name("rotate"), async {
        app.command("migrate").await.assert_successful();
        let key = unique_key("v5rot");
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            tenants().await.provision(&team).await.unwrap();
            let database = tenant_database(&key);
            let mut wrong = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for rotation in 1..=10 {
                let rotated = app
                    .command(&format!("tenants:db-users --rotate --tenant={key}"))
                    .await;
                let (user, stored) = credentials(&key).await;
                if rotated.exit_code() != 0 {
                    wrong.push(format!(
                        "rotation {rotation} failed: {}",
                        rotated.error_output().lines().next().unwrap_or_default()
                    ));
                }
                if !seen.insert(stored.clone()) {
                    wrong.push(format!("rotation {rotation} stored a password seen before"));
                }
                if !logs_in(&url, &user, &stored, &database).await {
                    wrong.push(format!(
                        "after rotation {rotation} the stored password doesn't log in"
                    ));
                }
                if logs_in(&url, &user, "", &database).await {
                    wrong.push(format!(
                        "after rotation {rotation} the account logs in with no password"
                    ));
                    break;
                }
                if rotation % 3 == 0 {
                    app.command(&format!("tenants:db-users --discard-old --tenant={key}"))
                        .await
                        .assert_successful();
                    if !logs_in(&url, &user, &stored, &database).await {
                        wrong.push(format!(
                            "after rotation {rotation} and --discard-old the stored password doesn't log in"
                        ));
                    }
                }
            }
            // The tenant itself, through the package, on the last password.
            let _ = app
                .command(&format!("tenants:db-users --tenant={key}"))
                .await;
            assert!(
                Box::pin(tenancy::run(&team, support::current_database()))
                    .await
                    .unwrap()
                    .ends_with(&key)
            );
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert!(report.mysql_user_left.is_none(), "{report}");
            assert!(wrong.is_empty(), "{}", wrong.join("; "));
        })
        .await;
    })
    .await;
}

/// V5-2: ten tenants provisioned in one process each get an account that logs in with its
/// stored password, and not with an empty one. (`CREATE USER … IDENTIFIED BY RANDOM PASSWORD`
/// has a different text each time, but the fix sends it as text too.)
#[laravel::test(app = ten_tenants_app)]
async fn fixed_v5_2_ten_tenants_provisioned_in_one_process_each_log_in(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("v5_2_provision") else {
        return;
    };
    with_database(&url, &central_name("ten"), async {
        app.command("migrate").await.assert_successful();
        let keys: Vec<String> = (0..10).map(|n| unique_key(&format!("v5p{n}"))).collect();
        with_cleanup(&url, &keys, async {
            let mut wrong = Vec::new();
            for key in &keys {
                tenants().await.provision(&Team(key.clone())).await.unwrap();
            }
            for key in &keys {
                let (user, stored) = credentials(key).await;
                let database = tenant_database(key);
                if !logs_in(&url, &user, &stored, &database).await {
                    wrong.push(format!("{key}'s stored password doesn't log in"));
                }
                if logs_in(&url, &user, "", &database).await {
                    wrong.push(format!("{key}'s account logs in with no password"));
                }
                assert!(
                    Box::pin(tenancy::run(
                        &Team(key.clone()),
                        support::current_database()
                    ))
                    .await
                    .unwrap()
                    .ends_with(key.as_str())
                );
            }
            for key in &keys {
                let report = tenants()
                    .await
                    .deprovision(&Team(key.clone()))
                    .await
                    .unwrap();
                assert!(report.mysql_user_left.is_none(), "{report}");
            }
            assert!(wrong.is_empty(), "{}", wrong.join("; "));
        })
        .await;
    })
    .await;
}

/// V5-2, the failure paths.
///
/// - A rotation forced to fail after the server changed the password (the credentials row
///   refuses the update) exits 1, and the tenant's stored password still logs in; an empty one
///   doesn't.
/// - An account left with an empty password (what V5-2 did) is reported by `tenants:doctor`,
///   and `tenants:db-users --rotate` gives it only a new password: afterwards the stored one
///   logs in, an empty one doesn't, and the doctor has nothing to report.
/// - An account statement that fails outright (the account was dropped behind the package's
///   back) is reported with the account's state, and makes no account. Since 0.1.0-beta.7 it
///   runs only with `--rotate --repair`; plain `--rotate` refuses first.
#[laravel::test(app = failed_rotation_app)]
async fn fixed_v5_2_a_failed_rotation_leaves_the_old_password_and_no_empty_one(app: Application) {
    if driver() != TestDriver::MySql {
        return;
    }
    let Some(url) = database_url("v5_2_failure") else {
        return;
    };
    with_database(&url, &central_name("rotfail"), async {
        app.command("migrate").await.assert_successful();
        let key = unique_key("v5fail");
        with_cleanup(&url, std::slice::from_ref(&key), async {
            let team = Team(key.clone());
            let central = laravel::db::connection(CENTRAL).unwrap();
            tenants().await.provision(&team).await.unwrap();
            let database = tenant_database(&key);
            let (user, before) = credentials(&key).await;
            let account = format!("'{user}'@'%'");

            // Forced failure mid-rotation, twice in a row.
            central
                .query(
                    "CREATE TRIGGER v5_no_update BEFORE UPDATE ON tenant_database_users \
                     FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'v5: not stored'",
                )
                .unprepared()
                .await
                .unwrap();
            for _ in 0..2 {
                app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                    .await
                    .assert_exit_code(1);
            }
            central
                .query("DROP TRIGGER v5_no_update")
                .unprepared()
                .await
                .unwrap();
            assert_eq!(
                credentials(&key).await.1,
                before,
                "the row kept what it had"
            );
            assert!(
                logs_in(&url, &user, &before, &database).await,
                "a failed rotation broke the stored password"
            );
            assert!(!logs_in(&url, &user, "", &database).await);

            // A rotation that works afterwards, then the damage V5-2 did.
            app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await
                .assert_successful();
            central
                .query(AssertSqlSafe(format!(
                    "ALTER USER {account} IDENTIFIED BY ''"
                )))
                .unprepared()
                .await
                .unwrap();
            assert!(logs_in(&url, &user, "", &database).await);
            let doctor = app.command("tenants:doctor").await;
            doctor.assert_exit_code(1);
            let said = format!("{}{}", doctor.output(), doctor.error_output());
            assert!(
                said.lines().any(|line| line.contains(key.as_str())
                    && line.contains("accepts an empty password")),
                "{said}"
            );
            app.command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await
                .assert_successful();
            let (_, recovered) = credentials(&key).await;
            assert!(logs_in(&url, &user, &recovered, &database).await);
            assert!(
                !logs_in(&url, &user, "", &database).await,
                "the empty password survived the rotation"
            );
            // Only this tenant's rows: the test's central database is under the tenant prefix
            // too, and this finder answers for any key.
            let doctor = app.command("tenants:doctor").await;
            let said = format!("{}{}", doctor.output(), doctor.error_output());
            assert!(
                !said.lines().any(|line| line.contains(key.as_str())
                    && (line.contains("empty") || line.contains("no MySQL user"))),
                "{said}"
            );

            // An account statement that fails outright. Since 0.1.0-beta.7 (R7-3) a password
            // the server refuses is repaired only with `--repair`: plain `--rotate` changes
            // nothing and says so, and `--rotate --repair` runs the statements.
            central
                .query(AssertSqlSafe(format!("DROP USER {account}")))
                .unprepared()
                .await
                .unwrap();
            let refused = app
                .command(&format!("tenants:db-users --rotate --tenant={key}"))
                .await;
            refused.assert_exit_code(1);
            assert!(
                refused.error_output().contains("--rotate --repair")
                    && refused.error_output().contains("nothing was changed"),
                "{}",
                refused.error_output()
            );
            let failed = app
                .command(&format!(
                    "tenants:db-users --rotate --repair --tenant={key}"
                ))
                .await;
            failed.assert_exit_code(1);
            assert!(
                failed
                    .error_output()
                    .contains("doesn't accept an empty password")
                    || failed.output().contains("doesn't accept an empty password"),
                "{}",
                failed.error_output()
            );
            assert!(
                support::leftover_mysql_users(&central)
                    .await
                    .iter()
                    .all(|(name, _)| *name != user),
                "a failed rotation made an account"
            );
            let report = tenants().await.deprovision(&team).await.unwrap();
            assert!(report.mysql_user_left.is_none(), "{report}");
        })
        .await;
    })
    .await;
}
