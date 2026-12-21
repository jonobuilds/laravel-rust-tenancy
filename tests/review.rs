//! Adversarial review tests. See `REVIEW.md`.
//!
//! Tests marked `#[ignore = "REVIEW F.."]` demonstrate a finding: each asserts the **safe**
//! behaviour, so it fails until the finding is fixed. Run them with:
//!
//! ```text
//! TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres \
//!     cargo test --all-features --test review -- --ignored
//! ```
//!
//! Tests without `#[ignore]` check areas the review found sound, and pass.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::num::NonZeroUsize;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::config::queue;
use laravel::model::{HasMany, model};
use laravel::queue::{Batch, job};
use laravel::routing::Router;
use laravel::session::Session;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::TenantStore;
use laravel_rust_tenancy::database::{AnyDatabaseManager, TenantDatabaseManager};
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::middleware::{BindSessionToTenant, InitializeTenancy};
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::resolvers::{FindWith, SubdomainResolver, find_with};
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, TenancyServiceProvider, Tenant, TenantKey, Tenants,
    belongs_to_tenant, tenancy,
};
use support::{
    CENTRAL, PREFIX, Team, database_app, database_builder, database_builder_on, database_url,
    execute, process_key, scalar, unreachable_url, url_or_unreachable, with_database,
    with_database_name, with_keys,
};

/// A throwaway key for these tests only.
const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

/// Knows every tenant.
fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn is(error: &laravel::Error, expected: &TenancyError) -> bool {
    error.downcast_ref::<TenancyError>() == Some(expected)
}

fn url_of(connection: &str) -> String {
    support::connection_target(connection)
}

// ---------------------------------------------------------------------------------------------
// F1 (critical): sessions are not bound to a tenant.
// ---------------------------------------------------------------------------------------------

fn session_app() -> Application {
    Application::configure()
        .with_config(|config, _env| support::tenant_cache_store(config))
        .replace_env(Env::from_iter([
            ("APP_ENV", "testing"),
            ("APP_KEY", TEST_APP_KEY),
        ]))
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider);
        })
        .with_config(|config, _env| {
            let tenancy = config.section_mut::<TenancyConfig>();
            tenancy.mode = Mode::SingleDatabase;
            tenancy.central_domains = vec!["example.test".into()];
        })
        .with_routing(|routing, _config| {
            routing.web(|route: &mut Router| {
                route
                    .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                    .middleware(BindSessionToTenant)
                    .group(|route| {
                        // Stands in for a login: the session records who signed in, and where.
                        route.get("/login", |session: Session| async move {
                            session.put("user_id", format!("admin of {}", tenancy::require_key()?));
                            Ok::<_, laravel::Error>("signed in")
                        });
                        route.get("/whoami", |session: Session| async move {
                            session
                                .get::<String>("user_id")
                                .unwrap_or_else(|| "guest".into())
                        });
                    });
            });
        })
        .create()
}

#[laravel::test(app = session_app)]
async fn f1_a_session_from_one_tenant_is_not_accepted_by_another(app: Application) {
    let login = app.get("http://acme.example.test/login").await;
    login.assert_status(200).assert_see("signed in");

    // The attacker replays acme's session cookie on globex's host: rejected, and the session is
    // invalidated.
    let replay = app
        .get("http://globex.example.test/whoami")
        .with_cookies_from(&login)
        .await;
    replay.assert_status(403);

    // Following the rejection, the session holds nothing from acme.
    app.get("http://globex.example.test/whoami")
        .with_cookies_from(&replay)
        .await
        .assert_status(200)
        .assert_see("guest");

    // The session still works on the tenant it belongs to.
    app.get("http://acme.example.test/whoami")
        .with_cookies_from(&login)
        .await
        .assert_status(200)
        .assert_see("admin of acme");
}

// ---------------------------------------------------------------------------------------------
// F2 (high): a template URL with `?dbname=` sends every tenant to the template's database.
// ---------------------------------------------------------------------------------------------

fn template_database() -> String {
    format!("{PREFIX}{}", process_key("dbn_tpl"))
}

fn dbname_app() -> Application {
    let url = url_or_unreachable();
    let template = format!("{url}?dbname={}", template_database());
    let sqlite = support::driver() == support::TestDriver::Sqlite;
    database_builder(&url, |_| {})
        .with_config(move |config, _env| {
            if sqlite {
                // SQLite refuses a hostile template at boot; the test installs one at run time
                // to reach the same check on a tenant's first use.
                return;
            }
            config.database.add_connection(
                "tenant_template",
                ConnectionConfig::new(template).acquire_timeout(5.seconds()),
            );
        })
        .create()
}

#[laravel::test(app = dbname_app)]
async fn f2_a_template_url_with_dbname_is_refused(_app: Application) {
    let Some(url) = database_url("f2") else {
        return;
    };

    if support::driver() == support::TestDriver::Sqlite {
        // The SQLite equivalent: a template whose VFS would put every tenant in one in-memory
        // database. (The boot check refuses it too; this reaches the check at registration.)
        laravel::db::manager().add_connection(
            "tenant_template",
            ConnectionConfig::new(format!(
                "sqlite://{}/central.sqlite?vfs=memdb",
                support::sqlite_dir().display()
            )),
        );
    }
    with_database(&url, &template_database(), async {
        with_keys(&url, vec![process_key("dbn_a")], |teams| async move {
            let error = Box::pin(tenancy::run(
                &teams[0],
                scalar("SELECT current_database()::text"),
            ))
            .await
            .unwrap_err();

            // Refused before any tenant query runs: the template would override every tenant's
            // database.
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::UnsupportedTemplate { .. })
                ),
                "{error}"
            );
        })
        .await;
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Single-database fixtures for F3, F7, F12 and the sound checks.
// ---------------------------------------------------------------------------------------------

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub title: String,
    #[default]
    pub views: i64,
    #[has_many]
    pub comments: HasMany<Comment>,
}

belongs_to_tenant!(Post, tenant_id);

#[model(hooks)]
pub struct Comment {
    pub id: i64,
    pub tenant_id: String,
    pub post_id: i64,
    pub body: String,
}

belongs_to_tenant!(Comment, tenant_id);

const A: &str = "tenant_a";
const B: &str = "tenant_b";

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("rv_{test}")))
}

fn single_app_for(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        |config| {
            config.mode = Mode::SingleDatabase;
        },
    )
    .create()
}

/// Posts 1 (tenant A) and 2 (tenant B), both slug `hello`.
async fn seed() {
    execute(
        "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL, \
         title TEXT NOT NULL, views BIGINT NOT NULL DEFAULT 0, UNIQUE (tenant_id, slug))",
    )
    .await;
    execute(
        "CREATE TABLE comments (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, post_id BIGINT NOT NULL, \
         body TEXT NOT NULL)",
    )
    .await;
    execute(
        "INSERT INTO posts (tenant_id, slug, title) VALUES \
         ('tenant_a', 'hello', 'A secret'), ('tenant_b', 'hello', 'B public')",
    )
    .await;
}

async fn with_shared<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        seed().await;
        Box::pin(body).await;
    })
    .await;
}

async fn post(id: i64) -> Post {
    Post::find(id).await.unwrap().unwrap()
}

// ---------------------------------------------------------------------------------------------
// F3 (high): queries started from `for_tenant()` don't constrain the values they write.
// ---------------------------------------------------------------------------------------------

fn f3_update_app() -> Application {
    single_app_for("f3u")
}

#[laravel::test(app = f3_update_app)]
async fn f3_a_scoped_mass_update_cannot_move_rows_into_another_tenant(_app: Application) {
    with_shared("f3u", async {
        // A post only B has, so the (tenant_id, slug) unique index doesn't block the move.
        execute("INSERT INTO posts (id, tenant_id, slug, title) VALUES (3, 'tenant_b', 'b-only', 'Injected')").await;

        let moved = Box::pin(tenancy::run(&Team(B.into()), async {
            Post::for_tenant()?.filter(Post::slug.eq("b-only")).update().tenant_id(A).await
        }))
        .await
        .unwrap();

        // Safe behaviour: refused, and B's post stays B's. Today: the row moves into tenant A,
        // where A's scoped queries now return content B wrote.
        assert!(
            matches!(moved.as_ref().map_err(|error| error.downcast_ref()), Err(Some(TenancyError::UncheckedTenantWrite { .. }))),
            "the mass update returned {moved:?}"
        );
        assert_eq!(post(3).await.tenant_id, B);
    })
    .await;
}

fn f3_upsert_app() -> Application {
    single_app_for("f3i")
}

#[laravel::test(app = f3_upsert_app)]
async fn f3_an_upsert_inside_tenant_b_cannot_overwrite_tenant_as_row(_app: Application) {
    with_shared("f3i", async {
        let result = Box::pin(tenancy::run(&Team(B.into()), async {
            Post::upsert(
                [laravel::model::row!(Post {
                    tenant_id: A.to_owned(),
                    slug: "hello".to_owned(),
                    title: "Overwritten by B".to_owned(),
                    views: 0
                })],
                [Post::tenant_id, Post::slug],
                [Post::title],
            )
            .await
        }))
        .await
        .unwrap();

        // Safe behaviour: refused, A's post untouched. Today: A's title is overwritten.
        assert!(
            matches!(
                result.as_ref().map_err(|error| error.downcast_ref()),
                Err(Some(TenancyError::UncheckedTenantWrite { .. }))
            ),
            "the upsert returned {result:?}"
        );
        assert_eq!(post(1).await.title, "A secret");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// F7 (medium): `first_or_create` searches every tenant's rows and returns another tenant's.
// ---------------------------------------------------------------------------------------------

fn f7_app() -> Application {
    single_app_for("f7")
}

#[laravel::test(app = f7_app)]
async fn f7_first_or_create_never_returns_another_tenants_row(_app: Application) {
    with_shared("f7", async {
        execute(
            "INSERT INTO posts (tenant_id, slug, title) VALUES ('tenant_a', 'a-only', 'A private')",
        )
        .await;

        // The framework's `first_or_create` is unscoped, like `find`; the scoped helper isn't.
        let found = Box::pin(tenancy::run(&Team(B.into()), async {
            Post::first_or_create_for_tenant(Post::slug.eq("a-only"), Post::create().title("Mine"))?
                .await
        }))
        .await
        .unwrap()
        .unwrap();

        // B gets a new row of its own, not A's.
        assert_eq!(
            (found.tenant_id.as_str(), found.title.as_str()),
            (B, "Mine")
        );
        let a_row = Post::query()
            .filter(Post::tenant_id.eq(A) & Post::slug.eq("a-only"))
            .first()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(a_row.title, "A private");
    })
    .await;
}

fn helpers_app() -> Application {
    single_app_for("helpers")
}

#[laravel::test(app = helpers_app)]
async fn scoped_helpers_and_the_write_guard(_app: Application) {
    with_shared("helpers", async {
        let b = Team(B.into());

        // insert_for_tenant: checked creates, the tenant column filled.
        let created = Box::pin(tenancy::run(
            &b,
            Post::insert_for_tenant([
                Post::create().slug("bulk-1").title("one"),
                Post::create().slug("bulk-2").title("two"),
            ]),
        ))
        .await
        .unwrap()
        .unwrap();
        assert!(created.iter().all(|post| post.tenant_id == B));

        // A forged tenant in one row rolls back the whole batch.
        let error = Box::pin(tenancy::run(
            &b,
            Post::insert_for_tenant([
                Post::create().slug("bulk-3").title("three"),
                Post::create().tenant_id(A).slug("forged").title("forged"),
            ]),
        ))
        .await
        .unwrap()
        .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");
        assert!(
            Post::query()
                .filter(Post::slug.eq("bulk-3"))
                .first()
                .await
                .unwrap()
                .is_none()
        );

        // upsert_for_tenant: updates B's own `hello`, never A's.
        let upserted = Box::pin(tenancy::run(
            &b,
            Post::upsert_for_tenant([(
                Post::slug.eq("hello"),
                Post::create().slug("hello").title("B updated"),
            )]),
        ))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(upserted[0].id, 2);
        assert_eq!(post(2).await.title, "B updated");
        assert_eq!(post(1).await.title, "A secret");

        // The guard refuses unchecked bulk inserts inside a tenant scope...
        let error = Box::pin(tenancy::run(&b, async {
            Post::insert([laravel::model::row!(Post {
                tenant_id: B.to_owned(),
                slug: "raw".to_owned(),
                title: "raw".to_owned(),
                views: 0
            })])
            .await
        }))
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::UncheckedTenantWrite { .. })
            ),
            "{error}"
        );

        // ...but not central code, which may write any tenant's rows on purpose.
        Box::pin(Post::insert([laravel::model::row!(Post {
            tenant_id: A.to_owned(),
            slug: "central".to_owned(),
            title: "from central".to_owned(),
            views: 0
        })]))
        .await
        .unwrap();

        // Mass updates that don't touch the tenant column are allowed.
        Box::pin(tenancy::run(&b, async {
            Post::for_tenant()?.update().title("renamed").await
        }))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(post(1).await.title, "A secret");
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// F12 (low): relation queries filter by foreign key only.
// ---------------------------------------------------------------------------------------------

fn f12_app() -> Application {
    single_app_for("f12")
}

#[laravel::test(app = f12_app)]
#[ignore = "REVIEW F12: relation queries aren't tenant-scoped; the planned row-level security closes it on PostgreSQL, and no database-enforced fix is planned on MySQL or SQLite"]
async fn f12_a_relation_only_returns_the_current_tenants_children(_app: Application) {
    with_shared("f12", async {
        // A child row of tenant B that points at A's post, as a bypass such as F3 could write.
        execute("INSERT INTO comments (tenant_id, post_id, body) VALUES ('tenant_b', 1, 'B private note')").await;

        let comments = Box::pin(tenancy::run(&Team(A.into()), async { post(1).await.comments().get().await }))
            .await
            .unwrap()
            .unwrap();

        // Safe behaviour: A sees none of B's comments. Today: B's note.
        assert!(
            comments.iter().all(|comment| comment.tenant_id == A),
            "A read {:?}",
            comments.iter().map(|comment| &comment.body).collect::<Vec<_>>()
        );
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// F4 (high): an empty `database_prefix` removes the drop guard and lets keys name any database.
// ---------------------------------------------------------------------------------------------

#[laravel::test]
async fn f4_an_empty_prefix_refuses_to_boot() {
    let app = database_app(&unreachable_url(), |config| {
        config.database_prefix = String::new();
    });

    let error = app.boot().await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::EmptyDatabasePrefix)
        ),
        "{error}"
    );
}

/// The prefix `tenancy_` makes tenant `unreachable`'s database `tenancy_unreachable`, which is
/// the central connection's database.
fn central_collision_app() -> Application {
    database_app(&unreachable_url(), |config| {
        config.database_prefix = "tenancy_".into();
    })
}

#[laravel::test(app = central_collision_app)]
async fn f4_a_tenant_whose_database_is_the_central_one_is_refused(_app: Application) {
    let mut ran = false;
    let error = tenancy::run(&Team("unreachable".into()), async { ran = true })
        .await
        .unwrap_err();

    assert!(!ran);
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantIsCentral { .. })
        ),
        "{error}"
    );
}

/// The central URL names its database in a way only the driver's own parser reads: on PostgreSQL
/// with `dbname`, which overrides its path; on MySQL and SQLite with a percent-encoded name,
/// which the driver decodes.
fn central_dbname_url() -> String {
    match support::driver() {
        support::TestDriver::Postgres => {
            "postgres://tenancy@127.0.0.1:1/other?dbname=tenancy_app".into()
        }
        support::TestDriver::MySql => "mysql://tenancy@127.0.0.1:1/tenancy%5Fapp".into(),
        support::TestDriver::Sqlite => format!(
            "sqlite://{}/tenancy%5Fapp.sqlite",
            support::sqlite_dir().display()
        ),
    }
}

fn central_dbname_app() -> Application {
    database_builder_on(&unreachable_url(), &central_dbname_url(), |config| {
        config.database_prefix = "tenancy_".into();
        // `app` is a reserved key by default; this test is about the central protection.
        config.reserved_keys.clear();
    })
    .create()
}

#[laravel::test(app = central_dbname_app)]
async fn f4_the_central_database_is_read_the_way_the_driver_reads_it(_app: Application) {
    let error = tenancy::run(&Team("app".into()), async {})
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantIsCentral { .. })
        ),
        "{error}"
    );

    // Tenant `other` maps to `tenancy_other`, which isn't the central database.
    tenancy::run(&Team("other".into()), async {}).await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// F8 (medium): the registry reuses a connection by name without checking whose it is.
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct HyphenStripped(String);

impl Tenant for HyphenStripped {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }

    // A plausible override: connection names without hyphens. (Keys are lowercase-only, so
    // the original case-folding override can no longer collide.)
    fn connection_name(&self) -> String {
        format!("tenant_{}", self.0.replace('-', ""))
    }
}

fn registry_app() -> Application {
    database_app(&unreachable_url(), |_| {})
}

#[laravel::test(app = registry_app)]
async fn f8_two_tenants_never_share_a_registered_connection(_app: Application) {
    tenancy::run(&HyphenStripped("ac-me".into()), async {})
        .await
        .unwrap();
    let mut ran = false;
    let error = tenancy::run(&HyphenStripped("acme".into()), async { ran = true })
        .await
        .unwrap_err();

    assert!(!ran);
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::ConnectionNameConflict { .. })
        ),
        "{error}"
    );
    let suffix = if support::driver() == support::TestDriver::Sqlite {
        ".sqlite"
    } else {
        ""
    };
    assert!(
        url_of("tenant_acme").ends_with(&format!("/{PREFIX}ac-me{suffix}")),
        "the registered connection changed"
    );
}

#[laravel::test(app = registry_app)]
async fn f8_a_connection_registered_at_runtime_cannot_be_taken_over(_app: Application) {
    let reports = "postgres://reports@127.0.0.1:1/reports";
    laravel::db::manager().add_connection("tenant_reports", ConnectionConfig::new(reports));

    let error = tenancy::run(&Team("reports".into()), async {})
        .await
        .unwrap_err();

    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::ConnectionNameTaken { .. })
        ),
        "{error}"
    );
    assert_eq!(url_of("tenant_reports"), reports);
}

// ---------------------------------------------------------------------------------------------
// F11 (low): a task from `tenancy::spawn` that outlives its scope can lose its connection.
// ---------------------------------------------------------------------------------------------

fn one_connection_app() -> Application {
    database_app(&unreachable_url(), |config| {
        config.connection_cache_size = NonZeroUsize::new(1).unwrap();
    })
}

#[laravel::test(app = one_connection_app)]
// The scope returns the spawned task's handle, to await after the scope ends.
#[allow(clippy::async_yields_async)]
async fn f11_a_spawned_task_keeps_its_tenant_connection_after_the_scope_ends(_app: Application) {
    let (resume, wait) = tokio::sync::oneshot::channel::<()>();
    let task = tenancy::run(&Team("a".into()), async move {
        tenancy::spawn(async move {
            let _ = wait.await;
            laravel::db::default_connection().map(|connection| connection.name().to_owned())
        })
    })
    .await
    .unwrap();

    // Another tenant enters; `a`'s lease ended with its scope, so `a` is evicted.
    tenancy::run(&Team("b".into()), async {}).await.unwrap();
    resume.send(()).unwrap();

    // Safe behaviour: the task still has its connection. Today: "connection `tenant_a` isn't
    // defined". This fails closed, but breaks the documented `tenancy::spawn` pattern.
    assert_eq!(task.await.unwrap().unwrap(), "tenant_a");
}

// ---------------------------------------------------------------------------------------------
// F6 (medium): framework features that use the plain cache share keys across tenants.
// ---------------------------------------------------------------------------------------------

/// `TenantStore` over the memory store as the default cache store.
fn cache_app() -> Application {
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_config(|config, _env| {
        config.cache.add_store(
            "tenant",
            laravel::config::cache::StoreConfig::custom(
                TenantStore::<laravel::cache::MemoryStore>::MEMORY_DRIVER,
            ),
        );
        config.cache.default = "tenant".into();
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(
                    laravel_rust_tenancy::resolvers::HeaderResolver::new(),
                    teams(),
                ))
                .group(|route| {
                    route
                        .get("/limited", || async { "ok" })
                        .middleware(laravel::http::middleware::Throttle::per_minute(1).global());
                });
        });
    })
    .create()
}

#[laravel::test(app = cache_app)]
async fn f6_framework_cache_entries_are_not_visible_across_tenants(_app: Application) {
    // Laravel's password broker stores `password_reset:web:{user id}` in the default store
    // (laravel-rust auth/passwords.rs:290). User IDs repeat across tenant databases.
    tenancy::run(
        &Team(A.into()),
        laravel::cache::put("password_reset:web:1", "A's pending reset", 1.minutes()),
    )
    .await
    .unwrap()
    .unwrap();
    let seen_by_b = tenancy::run(
        &Team(B.into()),
        laravel::cache::get::<String>("password_reset:web:1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(seen_by_b, None);

    // Central code has its own segment too.
    assert_eq!(
        laravel::cache::get::<String>("password_reset:web:1")
            .await
            .unwrap(),
        None
    );
    let seen_by_a = tenancy::run(
        &Team(A.into()),
        laravel::cache::get::<String>("password_reset:web:1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(seen_by_a.as_deref(), Some("A's pending reset"));
}

#[laravel::test(app = cache_app)]
async fn f6_two_tenants_hold_the_same_named_framework_lock(_app: Application) {
    let lock = |team: &'static str| async move {
        tenancy::run(&Team(team.into()), async {
            laravel::cache::lock("import", 1.minutes())
        })
        .await
        .unwrap()
        .unwrap()
    };
    let (a, b, a_again) = (lock(A).await, lock(B).await, lock(A).await);

    let acquire = |team: &'static str, lock: laravel::cache::Lock| async move {
        tenancy::run(&Team(team.into()), async move { lock.acquire().await })
            .await
            .unwrap()
            .unwrap()
    };
    assert!(acquire(A, a).await);
    assert!(
        acquire(B, b).await,
        "B takes the same name at the same time"
    );
    assert!(
        !acquire(A, a_again).await,
        "within A the lock still excludes"
    );
}

#[laravel::test(app = cache_app)]
async fn f6_the_rate_limiter_counts_per_tenant(_app: Application) {
    let attempt = |team: &'static str| async move {
        tenancy::run(
            &Team(team.into()),
            laravel::rate_limit::attempt("exports", laravel::rate_limit::Limit::per_minute(1)),
        )
        .await
        .unwrap()
        .unwrap()
    };
    assert!(attempt(A).await.is_ok());
    assert!(attempt(A).await.is_err(), "A is over its limit");
    assert!(attempt(B).await.is_ok(), "B has its own limit");
}

#[laravel::test(app = cache_app)]
async fn f6_http_throttle_counts_per_tenant(app: Application) {
    // A global throttle counts every client together, so only the tenant segment separates them.
    app.get("/limited")
        .header("x-tenant", A)
        .await
        .assert_status(200);
    app.get("/limited")
        .header("x-tenant", A)
        .await
        .assert_status(429);
    app.get("/limited")
        .header("x-tenant", B)
        .await
        .assert_status(200);
}

#[laravel::test(app = cache_app)]
async fn f6_a_tenant_cannot_flush_the_shared_store(_app: Application) {
    let error = tenancy::run(&Team(A.into()), laravel::cache::flush())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(TenancyError::TenantFlush)),
        "{error}"
    );
    laravel::cache::flush().await.unwrap();
}

// ---------------------------------------------------------------------------------------------
// F10 (low): a payload without its `tenant` field becomes a central job.
// ---------------------------------------------------------------------------------------------

#[test]
fn f10_a_missing_tenant_field_is_rejected() {
    // `#[derive(Queueable)]` decodes a missing field from `null` (queueable.rs:453), so `null`
    // must fail.
    let decoded = serde_json::from_value::<JobTenant>(serde_json::Value::Null);
    assert!(decoded.is_err(), "decoded as {decoded:?}");

    // A central job is explicit, and round-trips.
    let central = serde_json::to_value(JobTenant::central()).unwrap();
    assert_eq!(central, serde_json::json!({ "central": true }));
    assert_eq!(
        serde_json::from_value::<JobTenant>(central).unwrap(),
        JobTenant::central()
    );
}

// ---------------------------------------------------------------------------------------------
// F5 (medium): a job's `failed` hook and batch callbacks run outside the tenant scope.
// ---------------------------------------------------------------------------------------------

const QUEUE_DB: &str = "queue_db";

mod queue_tables {
    laravel::queue::tables!();
}

async fn record(what: &str) -> laravel::Result<()> {
    let database: String = laravel::db::default_connection()?
        .query(support::q("SELECT current_database()::text"))
        .scalar()
        .await?
        .unwrap_or_default();
    laravel::db::connection(QUEUE_DB)?
        .query(support::q(
            "INSERT INTO seen (what, tenant, database) VALUES ($1, $2, $3)",
        ))
        .bind(what)
        .bind(tenancy::current_key())
        .bind(database)
        .statement()
        .await?;
    Ok(())
}

#[derive(laravel::queue::Queueable)]
struct AlwaysFails {
    tenant: JobTenant,
}

#[job(name = "tenancy_review.always_fails", tries = 1)]
impl AlwaysFails {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record("handle").await?;
        Err(laravel::Error::msg("fails on purpose"))
    }

    async fn failed(self, _error: &laravel::Error) -> laravel::Result<()> {
        self.tenant.scope(&teams(), record("failed")).await?
    }
}

#[derive(laravel::queue::Queueable)]
struct Succeeds {
    tenant: JobTenant,
}

#[job(name = "tenancy_review.succeeds")]
impl Succeeds {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record("batch job").await
    }
}

#[derive(laravel::queue::Queueable)]
struct BatchDone {
    tenant: JobTenant,
}

#[laravel::queue::callback(name = "tenancy_review.batch_done")]
impl BatchDone {
    async fn then(self, _batch: &Batch) -> laravel::Result<()> {
        self.tenant.scope(&teams(), record("batch then")).await?
    }
}

fn hooks_queue_key() -> String {
    process_key("q_rv_hooks")
}

fn hooks_app() -> Application {
    let url = url_or_unreachable();
    let queue_url = with_database_name(&url, &format!("{PREFIX}{}", hooks_queue_key()));
    database_builder(&url, |_| {})
        .with_config(move |config, _env| {
            config.database.add_connection(
                QUEUE_DB,
                ConnectionConfig::new(queue_url).acquire_timeout(5.seconds()),
            );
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

#[laravel::test(app = hooks_app)]
async fn f5_failed_hooks_and_batch_callbacks_run_as_the_tenant(app: Application) {
    let Some(url) = database_url("f5") else {
        return;
    };

    with_keys(
        &url,
        vec![hooks_queue_key(), process_key("rv_hooks_t")],
        |teams| async move {
            let connection = laravel::db::connection(QUEUE_DB).unwrap();
            connection
                .transaction(async |tx| queue_tables::migrate(tx).await)
                .await
                .unwrap();
            connection
                .query(support::q(
                    "CREATE TABLE seen (what TEXT NOT NULL, tenant TEXT, database TEXT NOT NULL)",
                ))
                .statement()
                .await
                .unwrap();

            let tenant = &teams[1];
            tenancy::run(tenant, async {
                AlwaysFails {
                    tenant: JobTenant::require()?,
                }
                .dispatch()
                .on_queue("rv_hooks")
                .await?;
                laravel::queue::batch([Succeeds {
                    tenant: JobTenant::require()?,
                }])
                .then(BatchDone {
                    tenant: JobTenant::require()?,
                })
                .on_queue("rv_hooks")
                .await?;
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap()
            .unwrap();

            app.command("queue:work database --queue=rv_hooks --stop-when-empty --sleep=0")
                .await
                .assert_successful();

            let seen: Vec<(String, Option<String>, String)> = laravel::db::connection(QUEUE_DB)
                .unwrap()
                .query(support::q(
                    "SELECT what, tenant, database FROM seen ORDER BY what",
                ))
                .select()
                .await
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.try_get("what").unwrap(),
                        row.try_get("tenant").unwrap(),
                        row.try_get("database").unwrap(),
                    )
                })
                .collect();

            // Safe behaviour: every step runs as the tenant, on its database. Today: `failed` and
            // `batch then` run with no tenant, on the central database.
            let database = format!("{PREFIX}{}", tenant.0);
            for (what, key, db) in &seen {
                assert_eq!(
                    (key.as_deref(), db.as_str()),
                    (Some(tenant.0.as_str()), database.as_str()),
                    "`{what}` ran as {key:?} on {db}; everything seen: {seen:?}"
                );
            }
            assert_eq!(seen.len(), 4, "{seen:?}");
        },
    )
    .await;
}

// ---------------------------------------------------------------------------------------------
// F9 (low): `tenants:drop-database` drops any prefixed database, tenant or not.
// ---------------------------------------------------------------------------------------------

fn drop_app() -> Application {
    database_builder(&url_or_unreachable(), |_| {})
        .with_services(|app| {
            // A finder that knows no tenants.
            app.instance(Tenants::new(find_with(|_key: TenantKey| async {
                Ok(None::<Team>)
            })));
        })
        .create()
}

#[laravel::test(app = drop_app)]
async fn f9_drop_database_refuses_a_key_that_is_not_a_tenant(app: Application) {
    let Some(url) = database_url("f9") else {
        return;
    };
    let key = process_key("rv_notatenant");
    let database = format!("{PREFIX}{key}");

    with_database(&url, &database, async {
        let result = app
            .command(&format!("tenants:drop-database --tenant={key} --force"))
            .await;
        let manager = AnyDatabaseManager::from_config().unwrap();
        let still_there = manager.exists(&database).await.unwrap();

        // Safe behaviour: refused, because no tenant has this key.
        assert!(
            still_there,
            "a database no tenant owns was dropped: {}",
            result.output()
        );
        result
            .assert_exit_code(1)
            .assert_error_output_contains("--orphan");

        // Even with --orphan, a database with no marker isn't shown to be a tenant's, and is
        // refused (R8-2): it merely has the prefix.
        app.command(&format!(
            "tenants:drop-database --tenant={key} --force --orphan"
        ))
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("refusing to touch");
        assert!(manager.exists(&database).await.unwrap());

        // With --orphan, an orphan as a tenant leaves it, marked ready, is dropped.
        let direct = support::direct_connection(&url, &database);
        laravel_rust_tenancy::provisioning::mark_ready(&direct)
            .await
            .unwrap();
        direct.close().await;
        app.command(&format!(
            "tenants:drop-database --tenant={key} --force --orphan"
        ))
        .await
        .assert_successful()
        .assert_error_output_contains(&format!("dropped database {database}"));
        assert!(!manager.exists(&database).await.unwrap());
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Areas found sound. These pass.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = registry_app)]
async fn sound_run_inside_central_inside_run_switches_and_restores_connections(_app: Application) {
    let manager = laravel::db::manager;
    let seen = tenancy::run(&Team("a".into()), async {
        let outer = manager().default_connection_name();
        let (central, inner, central_key, inner_key) = tenancy::central(async {
            let central = manager().default_connection_name();
            let central_key = tenancy::current_key();
            let (inner, inner_key) = tenancy::run(&Team("b".into()), async {
                (manager().default_connection_name(), tenancy::current_key())
            })
            .await
            .unwrap();
            (central, inner, central_key, inner_key)
        })
        .await;
        let back = (manager().default_connection_name(), tenancy::current_key());
        (outer, central, central_key, inner, inner_key, back)
    })
    .await
    .unwrap();

    assert_eq!(seen.0, "tenant_a");
    assert_eq!((seen.1.as_str(), seen.2), (CENTRAL, None));
    assert_eq!(
        (seen.3.as_str(), seen.4.as_deref()),
        ("tenant_b", Some("b"))
    );
    assert_eq!(
        (seen.5.0.as_str(), seen.5.1.as_deref()),
        ("tenant_a", Some("a"))
    );
    assert_eq!(manager().default_connection_name(), CENTRAL);
}

#[laravel::test(app = registry_app)]
async fn sound_spawned_tasks_stay_on_the_tenant_database_without_the_key(_app: Application) {
    use laravel::db::manager;
    let (raw, framework) = tenancy::run(&Team("a".into()), async {
        // Raw tokio::spawn with the context, as the docs for `Context::scope` show.
        let context = laravel::context::Context::current().unwrap();
        let raw = tokio::spawn(
            context.scope(async { (tenancy::current_key(), manager().default_connection_name()) }),
        )
        .await
        .unwrap();
        let framework = laravel::task::spawn(async {
            (tenancy::current_key(), manager().default_connection_name())
        })
        .await
        .unwrap();
        (raw, framework)
    })
    .await
    .unwrap();

    // `Context::scope` re-applies the database default captured with the context, so both kinds
    // of task keep tenant `a`'s connection but lose the key. Tenant helpers fail closed, and no
    // query can reach another tenant's database. See F13 for the consequence for jobs.
    assert_eq!(raw, (None, "tenant_a".to_owned()));
    assert_eq!(framework, (None, "tenant_a".to_owned()));
}

// ---------------------------------------------------------------------------------------------
// F13 (low): a job dispatched from a spawned task inside a tenant scope is recorded as central.
// ---------------------------------------------------------------------------------------------

#[laravel::test(app = registry_app)]
async fn f13_a_job_built_in_a_spawned_task_keeps_the_tenant(_app: Application) {
    let (captured, connection) = tenancy::run(&Team("a".into()), async {
        laravel::task::spawn(async {
            (
                JobTenant::current(),
                laravel::db::manager().default_connection_name(),
            )
        })
        .await
        .unwrap()
    })
    .await
    .unwrap();

    // The task still queries tenant `a`'s database, so recording a central job is refused.
    assert_eq!(connection, "tenant_a");
    let error = captured.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantConnectionWithoutTenant { .. })
        ),
        "{error}"
    );

    // With tenancy::spawn, the task keeps the tenant.
    let captured = tenancy::run(&Team("a".into()), async {
        tenancy::spawn(async { JobTenant::current() })
            .await
            .unwrap()
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(captured.key().map(TenantKey::as_str), Some("a"));

    // Central code still records central jobs.
    assert_eq!(JobTenant::current().unwrap(), JobTenant::central());
}

#[test]
fn sound_cache_prefixes_cannot_collide() {
    // Tenant keys can't contain the `:` separator, so `tenant:{key}:{cache key}` is unambiguous
    // whatever the cache key contains.
    for key in ["a:b", "a:", ":a", "tenant:a"] {
        assert!(TenantKey::parse(key).is_err(), "{key} parsed");
    }
}

fn sound_writes_app() -> Application {
    single_app_for("sw")
}

#[laravel::test(app = sound_writes_app)]
async fn sound_instance_writes_through_other_apis_are_still_refused(_app: Application) {
    with_shared("sw", async {
        // update_or_create finds A's row unscoped, but updates it through the hooks.
        let error = Box::pin(tenancy::run(&Team(B.into()), async {
            Post::update_or_create(Post::id.eq(1), Post::create().title("Hijacked")).await
        }))
        .await
        .unwrap()
        .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        // increment goes through the update builder and its hooks.
        let mut stolen = post(1).await;
        let error = Box::pin(tenancy::run(&Team(B.into()), async {
            stolen.increment(Post::views, 1).await
        }))
        .await
        .unwrap()
        .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        // destroy runs the deleting hook for each row.
        let error = Box::pin(tenancy::run(&Team(B.into()), Post::destroy([1_i64])))
            .await
            .unwrap()
            .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        let row = post(1).await;
        assert_eq!((row.title.as_str(), row.views), ("A secret", 0));
        let _ = <Post as TenantModel>::unscoped;
    })
    .await;
}
