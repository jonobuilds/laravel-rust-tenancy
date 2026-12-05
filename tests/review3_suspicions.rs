//! REVIEW-3's unverified suspicions, each settled by a test.
//!
//! - `--orphan` and `TenantIsCentral` with a central URL that names no database: was a hole
//!   (PostgreSQL defaults to the user name, which the package read as "no database"); fixed.
//! - `tenants:doctor` with a quoted, mixed-case central table: was a hole (it asked for the
//!   lower-cased name only); fixed.
//! - Dollar-quoted and escape strings in the single-database guard: was a hole (a predicate
//!   inside `$$ … $$` looked like a top-level condition); fixed by refusing such mass writes.
//! - Native `SQLx` queries: confirmed, by the framework's design; they bypass both guards.
//!   Documented in the README.
//! - Queue debounce with a tenant cache store as the default: confirmed to fail open to "no
//!   debounce" for tenant-dispatched jobs, with nothing crossing tenants. Documented.
//! - A negative expiry on a tenant-signed URL: the framework clamps a negative span to zero, so
//!   the link expires now, not in the past. The tenant binding is unaffected.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::Mutex;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::model::model;
use laravel::queue::job;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::resolvers::{FindWith, HeaderResolver, find_with};
use laravel_rust_tenancy::signed::ValidateTenantSignature;
use laravel_rust_tenancy::{
    Mode, TenancyError, TenancyServiceProvider, TenantKey, Tenants, belongs_to_tenant, tenancy,
};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, execute, process_key,
    unreachable_url, url_or_unreachable, with_database, with_database_name,
};

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn nobody() -> Finder {
    fn find(_key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(None))
    }
    find_with(find as fn(_) -> _)
}

// ---------------------------------------------------------------------------------------------
// A central URL that names no database.
// ---------------------------------------------------------------------------------------------

/// The central connection's URL leaves the database implicit. On PostgreSQL it's
/// `postgres://tenancy_test@127.0.0.1:1`, so the server would use the user name, `tenancy_test`.
/// On SQLite it's a relative file, `tenancy_test.sqlite`, resolved against the application's base
/// path. With the prefix `tenancy_`, the tenant `test` maps to that same database. On MySQL a URL
/// without a database has none at all: the connection can't use one without naming it, so there
/// is no central database for a tenant to collide with. Nothing here connects.
fn nameless_central_url() -> &'static str {
    match support::driver() {
        support::TestDriver::Postgres => "postgres://tenancy_test@127.0.0.1:1",
        support::TestDriver::MySql => "mysql://tenancy_test@127.0.0.1:1",
        support::TestDriver::Sqlite => "sqlite:tenancy_test.sqlite",
    }
}

fn nameless_central_app() -> Application {
    database_builder_on(&unreachable_url(), nameless_central_url(), |config| {
        config.database_prefix = "tenancy_".into();
    })
    .with_services(|app| {
        app.instance(Tenants::new(nobody()));
    })
    .create()
}

#[laravel::test(app = nameless_central_app)]
async fn a_central_url_without_a_database_still_protects_the_central_database(app: Application) {
    if support::driver() == support::TestDriver::MySql {
        // No implicit database on MySQL: the central connection has none to protect, and the
        // tenant's database is a different one. (Verification is off on the unreachable URL.)
        assert_eq!(
            laravel_rust_tenancy_central_database(),
            None,
            "MySQL reads no database from the URL"
        );
        tenancy::run(&Team("test".into()), async {}).await.unwrap();
        // REVIEW-4 suspicion 5: with no central database named, the package can't tell the
        // schema the application uses for central tables from a tenant's, so it won't create,
        // migrate or drop a tenant database until the URL names one.
        let provisioned = Tenants::new(nobody())
            .resume_provisioning(
                &Team("test".into()),
                laravel_rust_tenancy::provisioning::IfReady::Refuse,
            )
            .await;
        assert!(
            provisioned.as_ref().is_err_and(|error| matches!(
                error.downcast_ref(),
                Some(TenancyError::CentralDatabaseUnknown { .. })
            )),
            "{provisioned:?}"
        );
        app.command("tenants:drop-database --tenant=test --force --orphan")
            .await
            .assert_failed();
        return;
    }
    let error = tenancy::run(&Team("test".into()), async {})
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantIsCentral { database }) if database == "tenancy_test"
        ),
        "{error}"
    );

    app.command("tenants:drop-database --tenant=test --force --orphan")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("central or template");
}

/// The central connection's database as the driver would read it: here, from its configuration.
fn laravel_rust_tenancy_central_database() -> Option<String> {
    let config = laravel::db::manager()
        .configuration(support::CENTRAL)
        .unwrap();
    let laravel::config::database::Source::Url(url) = config.source else {
        return None;
    };
    url.parse::<laravel::db::sqlx::mysql::MySqlConnectOptions>()
        .ok()?
        .get_database()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------------------------
// tenants:doctor and a quoted, mixed-case table.
// ---------------------------------------------------------------------------------------------

fn doctor_central() -> String {
    format!("{PREFIX}{}", process_key("r3s_doctor"))
}

fn doctor_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &doctor_central()),
        |config| {
            config.tenant_tables = vec!["notes".into()];
        },
    )
    .create()
}

#[laravel::test(app = doctor_app)]
async fn doctor_finds_a_quoted_mixed_case_central_table(app: Application) {
    let Some(url) = database_url("doctor_finds_a_quoted_mixed_case_central_table") else {
        return;
    };
    with_database(&url, &doctor_central(), async {
        let manager = laravel::db::manager();
        let setup = manager
            .connect(manager.configuration(support::CENTRAL).unwrap())
            .unwrap();
        setup
            .query(support::q(
                r#"CREATE TABLE "Notes" (id BIGINT PRIMARY KEY)"#,
            ))
            .statement()
            .await
            .unwrap();
        setup.close().await;

        // Each driver quotes identifiers its own way.
        let expected = if support::driver() == support::TestDriver::MySql {
            "notes (central: `Notes`)"
        } else {
            r#"notes (central: "Notes")"#
        };
        app.command("tenants:doctor")
            .await
            .assert_exit_code(1)
            .assert_output_contains(expected);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Dollar-quoted strings and native SQLx in single-database mode.
// ---------------------------------------------------------------------------------------------

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r3s_{test}")))
}

fn single_app(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

async fn with_posts<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared(test), async {
        execute(
            "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
             title TEXT NOT NULL)",
        )
        .await;
        execute("INSERT INTO posts (tenant_id, title) VALUES ('tenant_a', 'A'), ('tenant_b', 'B')")
            .await;
        Box::pin(body).await;
    })
    .await;
}

async fn tenants_left() -> Vec<String> {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q("SELECT tenant_id FROM posts ORDER BY id"))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("tenant_id").unwrap())
        .collect()
}

fn dollar_app() -> Application {
    single_app("dollar")
}

/// `$$ and posts.tenant_id = 'tenant_b' and $$` is one string: the statement deletes every row
/// whose title isn't that string, in every tenant. It must not count as scoped.
#[laravel::test(app = dollar_app)]
async fn a_predicate_inside_a_dollar_quoted_string_does_not_scope_a_delete(_app: Application) {
    with_posts("dollar", async {
        let result = Box::pin(tenancy::run(&Team("tenant_b".into()), async {
            laravel::db::default_connection()?
                .query(support::q(
                    "DELETE FROM posts WHERE title <> $$ and posts.tenant_id = 'tenant_b' and $$",
                ))
                .statement()
                .await
        }))
        .await
        .unwrap();
        if support::driver() == support::TestDriver::Postgres {
            assert!(
                matches!(
                    result.as_ref().map_err(|error| error.downcast_ref()),
                    Err(Some(TenancyError::UncheckedTenantWrite { .. }))
                ),
                "{result:?}"
            );
        } else {
            // Only PostgreSQL has dollar quoting. On MySQL `$$` is a column name and on SQLite a
            // parameter, so the predicate really is a conjunct there, and the guard reads it as
            // the database does: the statement is scoped, and fails on the unknown name.
            assert!(result.is_err(), "{result:?}");
        }
        assert_eq!(tenants_left().await, ["tenant_a", "tenant_b"]);
    })
    .await;
}

fn native_app() -> Application {
    single_app("native")
}

/// The framework doesn't run `before_executing` for native `SQLx` queries, so they bypass both
/// guards. This test records that; the README says so.
#[laravel::test(app = native_app)]
async fn native_sqlx_queries_bypass_the_guards_by_design(_app: Application) {
    let Some(url) = database_url("native_sqlx_queries_bypass_the_guards_by_design") else {
        return;
    };
    let shared_url = with_database_name(&url, &shared("native"));
    with_posts("native", async {
        use laravel::db::sqlx;
        let delete = "DELETE FROM posts WHERE tenant_id = 'tenant_a'";
        Box::pin(tenancy::run(&Team("tenant_b".into()), async {
            match support::driver() {
                support::TestDriver::Postgres => {
                    let pool = sqlx::PgPool::connect(&shared_url).await.unwrap();
                    sqlx::query(delete).execute(&pool).await.unwrap();
                    pool.close().await;
                }
                support::TestDriver::MySql => {
                    let pool = sqlx::MySqlPool::connect(&shared_url).await.unwrap();
                    sqlx::query(delete).execute(&pool).await.unwrap();
                    pool.close().await;
                }
                support::TestDriver::Sqlite => {
                    let pool = sqlx::SqlitePool::connect(&shared_url).await.unwrap();
                    sqlx::query(delete).execute(&pool).await.unwrap();
                    pool.close().await;
                }
            }
        }))
        .await
        .unwrap();
        assert_eq!(tenants_left().await, ["tenant_b"]);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Queue debounce with a tenant cache store as the default.
// ---------------------------------------------------------------------------------------------

const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

static RAN: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[derive(laravel::queue::Queueable)]
struct Debounced {
    group: String,
    label: String,
}

#[job(name = "r3s.debounced", debounce_for = 1.seconds())]
impl Debounced {
    fn debounce_id(&self) -> String {
        self.group.clone()
    }

    async fn handle(self) -> laravel::Result<()> {
        RAN.lock().unwrap().push(self.label);
        Ok(())
    }
}

fn debounce_app() -> Application {
    let url = url_or_unreachable();
    let queue_url = with_database_name(&url, &shared("debounce"));
    database_builder(&unreachable_url(), |_| {})
        .with_config(move |config, _env| {
            let mut connection = ConnectionConfig::new(queue_url).acquire_timeout(5.seconds());
            connection.max_connections = 4;
            config.database.add_connection(QUEUE_DB, connection);
            config.queue.default = "database".into();
            for connection in config.queue.connections.values_mut() {
                if let queue::ConnectionConfig::Database(connection) = connection {
                    connection.connection = Some(QUEUE_DB.into());
                }
            }
            if let queue::FailedJobs::Database(failed) = &mut config.queue.failed {
                failed.connection = Some(QUEUE_DB.into());
            }
            config.queue.batches.connection = Some(QUEUE_DB.into());
        })
        .create()
}

async fn dispatch(group: &str, label: &str) {
    Debounced {
        group: group.into(),
        label: label.into(),
    }
    .dispatch()
    .await
    .unwrap();
}

/// Centrally, a second dispatch supersedes the first. Inside a tenant scope the debounce key is
/// written to the tenant's cache segment, while the worker checks it centrally before any job
/// middleware runs, so both jobs run: debounce fails open, and nothing crosses tenants.
#[laravel::test(app = debounce_app)]
async fn debounce_fails_open_for_jobs_dispatched_inside_a_tenant_scope(app: Application) {
    let Some(url) = database_url("debounce_fails_open_for_jobs_dispatched_inside_a_tenant_scope")
    else {
        return;
    };
    with_database(&url, &shared("debounce"), async {
        laravel::db::connection(QUEUE_DB)
            .unwrap()
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();

        dispatch("central", "central 1").await;
        dispatch("central", "central 2").await;
        // The tenant scope only needs a registered connection name: nothing queries it.
        Box::pin(tenancy::run(&Team("deb_a".into()), async {
            dispatch("tenant", "tenant a 1").await;
            dispatch("tenant", "tenant a 2").await;
        }))
        .await
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        app.command("queue:work database --stop-when-empty --sleep=0")
            .await
            .assert_successful();

        let mut ran = RAN.lock().unwrap().clone();
        ran.sort();
        assert_eq!(ran, ["central 2", "tenant a 1", "tenant a 2"]);
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// A negative expiry on a tenant-signed URL.
// ---------------------------------------------------------------------------------------------

async fn download() -> String {
    format!(
        "download for {}",
        tenancy::current_key().unwrap_or_default()
    )
}

fn signed_app() -> Application {
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            (
                "APP_KEY",
                "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            ),
        ]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            laravel_rust_tenancy::workflows::configure(config);
            config
                .section_mut::<laravel_rust_tenancy::TenancyConfig>()
                .mode = Mode::SingleDatabase;
        })
        .with_routing(|routing, _config| {
            routing.routes(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                    .group(|route| {
                        route.get("/link", || async {
                            laravel_rust_tenancy::signed::temporary_signed_route(
                                download,
                                (-60).seconds(),
                                Vec::<(&str, &str)>::new(),
                            )
                        });
                        route.middleware(ValidateTenantSignature).group(|route| {
                            route.get("/download", download);
                        });
                    });
            });
        })
        .create()
}

/// The framework clamps a negative span to zero, so the link's `expires` is now, not a minute
/// ago. It's still bound to its tenant.
#[laravel::test(app = signed_app)]
async fn a_negative_expiry_is_clamped_to_now_and_stays_bound_to_its_tenant(app: Application) {
    let url = app.get("/link").header("X-Tenant", "acme").await.text();
    let expires: u64 = url
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("expires="))
        .expect("an expires parameter")
        .parse()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        expires + 2 >= now && expires <= now + 1,
        "expires {expires} is not now ({now})"
    );

    let path = &url[url.find("/download").unwrap()..];
    app.get(path)
        .header("X-Tenant", "globex")
        .await
        .assert_status(403);
}
