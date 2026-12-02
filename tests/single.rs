//! Milestone 6: single-database mode against a real PostgreSQL server.
//!
//! Each test's shared database is `tenancy_test_s_<test>_<pid>`, holding a `posts` table with a
//! `tenant_id` column. Rows are created directly in SQL, so a test controls which tenant owns
//! them.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::model;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::{BelongsToTenant, TenantBound, TenantModel};
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

const A: &str = "tenant_a";
const B: &str = "tenant_b";

fn a() -> Team {
    Team(A.into())
}

fn b() -> Team {
    Team(B.into())
}

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("s_{test}")))
}

fn single_app(test: &str, routes: impl FnOnce(&mut Router) + 'static) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        |config| {
            config.mode = Mode::SingleDatabase;
        },
    )
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

/// Create `posts` with one `hello` post for each of tenants A (id 1) and B (id 2).
async fn seed() {
    execute(
        "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL, \
         title TEXT NOT NULL, UNIQUE (tenant_id, slug))",
    )
    .await;
    execute(
        "INSERT INTO posts (tenant_id, slug, title) VALUES \
         ('tenant_a', 'hello', 'A secret'), ('tenant_b', 'hello', 'B public')",
    )
    .await;
}

fn is(error: &laravel::Error, expected: &TenancyError) -> bool {
    error.downcast_ref::<TenancyError>() == Some(expected)
}

/// Run `body` against a seeded shared database for `test`, or skip without a server.
async fn with_shared<Fut: Future<Output = ()>>(test: &str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        seed().await;
        Box::pin(body).await;
    })
    .await;
}

// Reads

const READS: &str = "reads";

fn reads_app() -> Application {
    single_app(READS, |_| {})
}

#[laravel::test(app = reads_app)]
async fn for_tenant_reads_only_the_current_tenants_rows(_app: Application) {
    with_shared(READS, async {
        let titles = |team: Team| async move {
            tenancy::run(&team, async { Post::for_tenant()?.get().await })
                .await
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|post| post.title)
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(a()).await, ["A secret"]);
        assert_eq!(titles(b()).await, ["B public"]);

        // B can't reach A's row by key through the scoped query.
        let found = tenancy::run(&b(), async { Post::for_tenant()?.find(1).await })
            .await
            .unwrap()
            .unwrap();
        assert!(found.is_none());

        // Outside a tenant scope, the scoped query refuses to start.
        assert!(is(
            &Post::for_tenant().unwrap_err(),
            &TenancyError::NoTenant
        ));
        assert!(is(
            &tenancy::central(async { Post::for_tenant().map(|_| ()) })
                .await
                .unwrap_err(),
            &TenancyError::NoTenant
        ));
    })
    .await;
}

// Writes

const CREATES: &str = "creates";

fn creates_app() -> Application {
    single_app(CREATES, |_| {})
}

const WRITES: &str = "writes";

fn writes_app() -> Application {
    single_app(WRITES, |_| {})
}

async fn unscoped(id: i64) -> Post {
    Post::find(id).await.unwrap().unwrap()
}

#[laravel::test(app = creates_app)]
async fn creates_fill_the_tenant_column_and_refuse_another_tenants_key(_app: Application) {
    with_shared(CREATES, async {
        let created = tenancy::run(&b(), async {
            Post::create().slug("new").title("Mine").await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(created.tenant_id, B);

        let error = tenancy::run(&b(), async {
            Post::create()
                .tenant_id(A)
                .slug("forged")
                .title("Forged")
                .await
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        let error = Post::create()
            .tenant_id(A)
            .slug("central")
            .title("Central")
            .await
            .unwrap_err();
        assert!(is(&error, &TenancyError::NoTenant), "{error}");

        let forged = Post::query()
            .filter(Post::slug.eq("forged"))
            .first()
            .await
            .unwrap();
        assert!(forged.is_none(), "the refused create wrote a row");
    })
    .await;
}

#[laravel::test(app = writes_app)]
async fn updating_or_deleting_another_tenants_row_is_refused(_app: Application) {
    with_shared(WRITES, async {
        // An unscoped read can still return A's row inside B's scope.
        let mut stolen = tenancy::run(&b(), unscoped(1)).await.unwrap();
        assert_eq!(stolen.tenant_id, A);

        let error = tenancy::run(&b(), async { stolen.update().title("Defaced").await })
            .await
            .unwrap()
            .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        let stolen = unscoped(1).await;
        let error = tenancy::run(&b(), stolen.delete())
            .await
            .unwrap()
            .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");

        let row = unscoped(1).await;
        assert_eq!(
            (row.tenant_id.as_str(), row.title.as_str()),
            (A, "A secret")
        );

        // An update whose values already match the instance changes nothing, so no hook runs
        // and nothing is written, even inside another tenant's scope.
        let mut stale = unscoped(1).await;
        stale.title = "Defaced".into();
        tenancy::run(&b(), async { stale.update().title("Defaced").await })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unscoped(1).await.title,
            "A secret",
            "a no-op update wrote to another tenant's row"
        );

        // Moving one's own row to another tenant is refused too.
        let mut own = unscoped(2).await;
        let error = tenancy::run(&b(), async { own.update().tenant_id(A).await })
            .await
            .unwrap()
            .unwrap_err();
        assert!(is(&error, &TenancyError::WrongTenant), "{error}");
        assert_eq!(unscoped(2).await.tenant_id, B);

        // The owner can still update and delete its row.
        let mut own = unscoped(1).await;
        tenancy::run(&a(), async { own.update().title("Edited").await })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unscoped(1).await.title, "Edited");
        tenancy::run(&a(), unscoped(1).await.delete())
            .await
            .unwrap()
            .unwrap();
        assert!(Post::find(1).await.unwrap().is_none());

        // Outside a tenant scope, writes are refused.
        let error = unscoped(2).await.delete().await.unwrap_err();
        assert!(is(&error, &TenancyError::NoTenant), "{error}");
    })
    .await;
}

// Route model binding

const BINDING: &str = "binding";

fn binding_app() -> Application {
    single_app(BINDING, |route: &mut Router| {
        let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
        route
            .middleware(InitializeTenancy::new(
                laravel_rust_tenancy::resolvers::HeaderResolver::new(),
                teams,
            ))
            .group(|route| {
                route.get("/posts/{post}", |post: Post| async move { post.title });
                route.get(
                    "/scoped/{post}",
                    |TenantBound(post): TenantBound<Post>| async move { post.title },
                );
            });
    })
}

#[laravel::test(app = binding_app)]
async fn unscoped_binding_leaks_and_tenant_bound_does_not(app: Application) {
    with_shared(BINDING, async {
        // Laravel's binding finds the row by key alone: tenant B reads tenant A's post.
        app.get("/posts/1")
            .header("x-tenant", B)
            .await
            .assert_status(200)
            .assert_see("A secret");

        // TenantBound responds 404 for another tenant's row, and binds the tenant's own.
        app.get("/scoped/1")
            .header("x-tenant", B)
            .await
            .assert_status(404);
        app.get("/scoped/2")
            .header("x-tenant", B)
            .await
            .assert_status(200)
            .assert_see("B public");
        app.get("/scoped/1")
            .header("x-tenant", A)
            .await
            .assert_status(200)
            .assert_see("A secret");
    })
    .await;
}

// The tenant column helpers.

#[test]
fn the_tenant_column_is_the_models_column() {
    assert_eq!(<Post as BelongsToTenant>::TENANT_COLUMN.name(), "tenant_id");
}

// REVIEW-3 R3-1: no write token outlives the operation that was given it.

const TOKENS: &str = "tokens";

fn tokens_app() -> Application {
    single_app(TOKENS, |_| {})
}

/// An unchecked update of tenant A's post, which the guard must refuse in tenant B's scope.
async fn unchecked_update_is_refused() -> bool {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q("UPDATE posts SET title = 'taken' WHERE id = 1"))
        .statement()
        .await
        .is_err_and(|error| {
            matches!(
                error.downcast_ref(),
                Some(TenancyError::UncheckedTenantWrite { .. })
            )
        })
}

/// After every model write, completed or failed, the scope holds no write token, and an
/// unchecked update straight after it is refused.
#[laravel::test(app = tokens_app)]
async fn no_write_token_survives_a_completed_or_failed_operation(_app: Application) {
    with_shared(TOKENS, async {
        Box::pin(tenancy::run(&b(), async {
            let after = |label: &str| {
                assert_eq!(tenancy::__write_tokens(), 0, "a token survived {label}");
            };

            // Completed: create, update, delete.
            let mut post = Post::create().slug("t").title("T").await.unwrap();
            after("a create");
            assert!(unchecked_update_is_refused().await);
            post.update().title("T2").await.unwrap();
            after("an update");
            assert!(unchecked_update_is_refused().await);

            // A save with no changes runs neither the hook nor a statement.
            post.update().await.unwrap();
            after("an empty update");

            // Failed at the statement: a duplicate slug violates the unique index.
            let duplicate = Post::create().slug("t").title("again").await;
            assert!(duplicate.is_err());
            after("a create that failed in the database");
            assert!(unchecked_update_is_refused().await);

            // Failed in the hook: another tenant's row, loaded without the tenant filter.
            let mut stolen = unscoped(1).await;
            assert!(stolen.update().title("x").await.is_err());
            after("an update the hook refused");
            let stolen = unscoped(1).await;
            assert!(stolen.delete().await.is_err());
            after("a delete the hook refused");
            assert!(unchecked_update_is_refused().await);

            post.delete().await.unwrap();
            after("a delete");
            assert!(unchecked_update_is_refused().await);
        }))
        .await
        .unwrap();
    })
    .await;
}
