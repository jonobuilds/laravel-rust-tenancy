//! `TenantBound<M>`: route model binding that looks only among the current tenant's rows.
//!
//! Each test's shared database is `tenancy_test_tb_<test>_<pid>`. Tenants `acme` and `globex` own
//! rows with the same slugs, inserted directly in SQL, so a lookup that isn't filtered by tenant
//! can find the wrong one first.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::http::Request;
use laravel::model::{BelongsTo, HasMany, model};
use laravel::routing::{Bound, Params, Router};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::TenantBound;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

#[model(hooks)]
pub struct Project {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many]
    pub notes: HasMany<Note>,
}

belongs_to_tenant!(Project, tenant_id);

#[model(hooks)]
pub struct Note {
    pub id: i64,
    pub tenant_id: String,
    pub project_id: i64,
    pub slug: String,
}

belongs_to_tenant!(Note, tenant_id);

/// Scoped to its note from the child's side.
#[model(hooks)]
pub struct Comment {
    pub id: i64,
    pub tenant_id: String,
    pub note_id: i64,
    pub slug: String,
    #[belongs_to]
    pub note: BelongsTo<Note>,
}

belongs_to_tenant!(Comment, tenant_id);

/// Has no relationship to any other model.
#[model(hooks)]
pub struct Tag {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
}

belongs_to_tenant!(Tag, tenant_id);

/// Found by its slug on every route.
#[model(hooks, route_key = "slug")]
pub struct Page {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
}

belongs_to_tenant!(Page, tenant_id);

const ACME: &str = "acme";
const GLOBEX: &str = "globex";

/// The rows, in the order `ids` gives for `(globex, acme)`. Every slug exists for both tenants.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    GlobexFirst,
    AcmeFirst,
}

async fn create_tables() {
    for sql in [
        "CREATE TABLE projects (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL)",
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, project_id BIGINT NOT NULL, slug TEXT NOT NULL)",
        "CREATE TABLE comments (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, note_id BIGINT NOT NULL, slug TEXT NOT NULL)",
        "CREATE TABLE tags (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL)",
        "CREATE TABLE pages (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL)",
    ] {
        execute(sql).await;
    }
}

/// Globex's project 1, note 3, comment 7, tag 9 and page 11, and Acme's project 2, note 4,
/// comment 8, tag 10 and page 12, with the same slugs. Acme also has project 5 with note 6.
async fn seed(order: Order) {
    create_tables().await;
    let globex = [
        "INSERT INTO projects (id, tenant_id, slug) VALUES (1, 'globex', 'site')",
        "INSERT INTO notes (id, tenant_id, project_id, slug) VALUES (3, 'globex', 1, 'about')",
        "INSERT INTO comments (id, tenant_id, note_id, slug) VALUES (7, 'globex', 3, 'first')",
        "INSERT INTO tags (id, tenant_id, slug) VALUES (9, 'globex', 'red')",
        "INSERT INTO pages (id, tenant_id, slug) VALUES (11, 'globex', 'home')",
    ];
    let acme = [
        "INSERT INTO projects (id, tenant_id, slug) VALUES (2, 'acme', 'site'), (5, 'acme', 'blog')",
        "INSERT INTO notes (id, tenant_id, project_id, slug) VALUES (4, 'acme', 2, 'about'), (6, 'acme', 5, 'draft')",
        "INSERT INTO comments (id, tenant_id, note_id, slug) VALUES (8, 'acme', 4, 'first')",
        "INSERT INTO tags (id, tenant_id, slug) VALUES (10, 'acme', 'red')",
        "INSERT INTO pages (id, tenant_id, slug) VALUES (12, 'acme', 'home')",
    ];
    let (first, second) = match order {
        Order::GlobexFirst => (globex, acme),
        Order::AcmeFirst => (acme, globex),
    };
    for sql in first.into_iter().chain(second) {
        execute(sql).await;
    }
}

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tb_{test}")))
}

fn app_in(test: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        move |config| config.mode = mode,
    )
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

async fn with_shared<Fut: Future<Output = ()>>(test: &str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        Box::pin(body).await;
    })
    .await;
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            item_1_routes(route);
            item_2_routes(route);
        });
}

fn item_1_routes(route: &mut Router) {
    async fn note(TenantBound(note): TenantBound<Note>) -> String {
        format!("note {} of {}", note.id, note.tenant_id)
    }

    route.get("/notes/{note}", note);
    route.get("/notes/by-slug/{note:slug}", note);
    route.get(
        "/pages/{page}",
        |TenantBound(page): TenantBound<Page>| async move {
            format!("page {} of {}", page.id, page.tenant_id)
        },
    );
    // Both bound with `TenantBound`, by custom keys, so the note is scoped to the project.
    route.get(
        "/projects/{project:slug}/notes/{note:slug}",
        |TenantBound(project): TenantBound<Project>, TenantBound(note): TenantBound<Note>| async move {
            format!(
                "project {} of {}, note {} of {}",
                project.id, project.tenant_id, note.id, note.tenant_id
            )
        },
    );
    // By primary keys, scoped with `scope_bindings`.
    route
        .get(
            "/projects/by-key/{project}/notes/{note}",
            |TenantBound(project): TenantBound<Project>, TenantBound(note): TenantBound<Note>| async move {
                format!("project {}, note {}", project.id, note.id)
            },
        )
        .scope_bindings();
    // Three levels, the last scoped from the child's side.
    route.get(
        "/projects/{project:slug}/notes/{note:slug}/comments/{comment:slug}",
        |TenantBound(comment): TenantBound<Comment>| async move {
            format!("comment {} of {}", comment.id, comment.tenant_id)
        },
    );
    // Only the child is a `TenantBound`: its parent is still found among the tenant's rows.
    route.get(
        "/plain-parent/{project:slug}/notes/{note:slug}",
        |_: Project, TenantBound(note): TenantBound<Note>| async move {
            format!("note {} of {}", note.id, note.tenant_id)
        },
    );
}

fn item_2_routes(route: &mut Router) {
    route.get(
        "/plain/{project:slug}/tags/{tag:slug}",
        |_: Project, tag: Tag| async move { format!("tag {}", tag.id) },
    );
    route.get(
        "/bound/{project:slug}/tags/{tag:slug}",
        |_: TenantBound<Project>, tag: TenantBound<Tag>| async move { format!("tag {}", tag.id) },
    );
    route.get(
        "/bound-parent/{project:slug}/tags/{tag:slug}",
        |_: TenantBound<Project>, tag: Tag| async move { format!("tag {}", tag.id) },
    );
    route.get(
        "/bound-child/{project:slug}/tags/{tag:slug}",
        |_: Bound<Project>, tag: TenantBound<Tag>| async move { format!("tag {}", tag.id) },
    );
    route.get(
        "/bound-result/{project:slug}/tags/{tag:slug}",
        |_: laravel::Result<TenantBound<Project>>, tag: TenantBound<Tag>| async move {
            format!("tag {}", tag.id)
        },
    );
    // The developer's message, which the response hides, is the framework's.
    route.get(
        "/messages/{project:slug}/tags/{tag:slug}",
        |_: TenantBound<Project>, request: Request| async move {
            let ours = TenantBound::<Tag>::load(&request).await.unwrap_err();
            let framework = request.bound::<Tag>().await.unwrap_err();
            assert_eq!(ours.to_string(), framework.to_string());
            ours.to_string()
        },
    );
    route
        .get(
            "/unscoped/{project:slug}/tags/{tag:slug}",
            |_: TenantBound<Project>, tag: TenantBound<Tag>| async move {
                format!("tag {}", tag.id)
            },
        )
        .without_scoped_bindings();
    // The handler doesn't bind a model to `{project}`, so there's nothing to scope the tag to.
    route.get(
        "/no-parent/{project}/tags/{tag:slug}",
        |Params((_, _)): Params<(String, String)>, tag: TenantBound<Tag>| async move {
            format!("tag {}", tag.id)
        },
    );
}

async fn get(app: &Application, tenant: &str, path: &str) -> (u16, String) {
    let response = app
        .get(path)
        .header("x-tenant", tenant)
        .header("accept", "application/json")
        .await;
    (response.status().as_u16(), response.text())
}

async fn assert_ok(app: &Application, tenant: &str, path: &str, expected: &str) {
    assert_eq!(
        get(app, tenant, path).await,
        (200, expected.to_owned()),
        "{path} on {tenant}"
    );
}

async fn assert_status(app: &Application, tenant: &str, path: &str, expected: u16) {
    let (status, body) = get(app, tenant, path).await;
    assert_eq!(status, expected, "{path} on {tenant}: {body}");
}

// Item 1: the tenant filter is in the lookup.

/// Each tenant finds its own row, and never the other's, whichever was inserted first.
async fn binds_the_tenants_own_rows(app: &Application) {
    // By a custom key that both tenants use.
    assert_ok(app, ACME, "/notes/by-slug/about", "note 4 of acme").await;
    assert_ok(app, GLOBEX, "/notes/by-slug/about", "note 3 of globex").await;
    // A slug that only the other tenant uses.
    assert_ok(app, ACME, "/notes/by-slug/draft", "note 6 of acme").await;
    assert_status(app, GLOBEX, "/notes/by-slug/draft", 404).await;
    assert_status(app, ACME, "/notes/by-slug/missing", 404).await;

    // By the model's own route key, when that isn't the primary key.
    assert_ok(app, ACME, "/pages/home", "page 12 of acme").await;
    assert_ok(app, GLOBEX, "/pages/home", "page 11 of globex").await;

    // By primary key: another tenant's row, a missing one and an unparsable key all respond 404.
    assert_ok(app, ACME, "/notes/4", "note 4 of acme").await;
    assert_ok(app, GLOBEX, "/notes/3", "note 3 of globex").await;
    assert_status(app, ACME, "/notes/3", 404).await;
    assert_status(app, GLOBEX, "/notes/4", 404).await;
    assert_status(app, ACME, "/notes/999", 404).await;
    assert_status(app, ACME, "/notes/about", 404).await;
}

async fn binds_nested_rows(app: &Application) {
    // Parent and child slugs both exist for both tenants.
    let nested = "/projects/site/notes/about";
    assert_ok(app, ACME, nested, "project 2 of acme, note 4 of acme").await;
    assert_ok(app, GLOBEX, nested, "project 1 of globex, note 3 of globex").await;

    // The child is still scoped to its parent: `draft` is in Acme's other project.
    assert_status(app, ACME, "/projects/site/notes/draft", 404).await;
    assert_ok(
        app,
        ACME,
        "/projects/blog/notes/draft",
        "project 5 of acme, note 6 of acme",
    )
    .await;
    assert_status(app, GLOBEX, "/projects/blog/notes/draft", 404).await;

    // By primary keys.
    assert_ok(app, ACME, "/projects/by-key/2/notes/4", "project 2, note 4").await;
    assert_status(app, ACME, "/projects/by-key/2/notes/6", 404).await;
    assert_status(app, ACME, "/projects/by-key/1/notes/3", 404).await;
    assert_status(app, ACME, "/projects/by-key/2/notes/3", 404).await;

    // Every ancestor is looked up among the tenant's rows, not only the last parent.
    let deep = "/projects/site/notes/about/comments/first";
    assert_ok(app, ACME, deep, "comment 8 of acme").await;
    assert_ok(app, GLOBEX, deep, "comment 7 of globex").await;
    assert_status(app, ACME, "/projects/blog/notes/about/comments/first", 404).await;

    let plain = "/plain-parent/site/notes/about";
    assert_ok(app, ACME, plain, "note 4 of acme").await;
    assert_ok(app, GLOBEX, plain, "note 3 of globex").await;
}

const GLOBEX_FIRST: &str = "globex_first";

fn globex_first_app() -> Application {
    app_in(GLOBEX_FIRST, Mode::SingleDatabase)
}

#[laravel::test(app = globex_first_app)]
async fn binds_the_tenants_own_rows_when_the_other_tenants_were_inserted_first(app: Application) {
    with_shared(GLOBEX_FIRST, async {
        seed(Order::GlobexFirst).await;
        binds_the_tenants_own_rows(&app).await;
    })
    .await;
}

const ACME_FIRST: &str = "acme_first";

fn acme_first_app() -> Application {
    app_in(ACME_FIRST, Mode::SingleDatabase)
}

#[laravel::test(app = acme_first_app)]
async fn binds_the_tenants_own_rows_when_they_were_inserted_first(app: Application) {
    with_shared(ACME_FIRST, async {
        seed(Order::AcmeFirst).await;
        binds_the_tenants_own_rows(&app).await;
    })
    .await;
}

const NESTED_GLOBEX_FIRST: &str = "nested_g";

fn nested_globex_first_app() -> Application {
    app_in(NESTED_GLOBEX_FIRST, Mode::SingleDatabase)
}

#[laravel::test(app = nested_globex_first_app)]
async fn binds_nested_rows_when_the_other_tenants_were_inserted_first(app: Application) {
    with_shared(NESTED_GLOBEX_FIRST, async {
        seed(Order::GlobexFirst).await;
        binds_nested_rows(&app).await;
    })
    .await;
}

const NESTED_ACME_FIRST: &str = "nested_a";

fn nested_acme_first_app() -> Application {
    app_in(NESTED_ACME_FIRST, Mode::SingleDatabase)
}

#[laravel::test(app = nested_acme_first_app)]
async fn binds_nested_rows_when_they_were_inserted_first(app: Application) {
    with_shared(NESTED_ACME_FIRST, async {
        seed(Order::AcmeFirst).await;
        binds_nested_rows(&app).await;
    })
    .await;
}

// Item 2: a `TenantBound` parent counts as a bound parent.

const UNRELATED: &str = "unrelated";

fn unrelated_app() -> Application {
    app_in(UNRELATED, Mode::SingleDatabase)
}

/// No relationship connects tags to projects, so a route that scopes one to the other is a
/// mistake, and responds 500 whichever way its models are bound.
#[laravel::test(app = unrelated_app)]
async fn a_nested_route_with_no_relationship_fails(app: Application) {
    with_shared(UNRELATED, async {
        seed(Order::GlobexFirst).await;
        for tenant in [ACME, GLOBEX] {
            for binding in [
                "plain",
                "bound",
                "bound-parent",
                "bound-child",
                "bound-result",
            ] {
                assert_status(&app, tenant, &format!("/{binding}/site/tags/red"), 500).await;
            }
        }

        let (status, message) = get(&app, ACME, "/messages/site/tags/red").await;
        assert_eq!(status, 200, "{message}");
        assert!(
            message.contains("no relationship connects `Tag` to `Project`"),
            "{message}"
        );

        // Without scoped bindings, or a bound parent, the tag is one of the tenant's.
        for route in ["unscoped", "no-parent"] {
            let path = format!("/{route}/site/tags/red");
            assert_ok(&app, ACME, &path, "tag 10").await;
            assert_ok(&app, GLOBEX, &path, "tag 9").await;
        }
    })
    .await;
}

// Database-per-tenant mode.

const PER_TENANT: &str = "per_tenant";

fn per_tenant_app() -> Application {
    app_in(PER_TENANT, Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn binds_in_the_tenants_own_database(app: Application) {
    let Some(url) = database_url(PER_TENANT) else {
        return;
    };
    with_database(&url, &shared_database(PER_TENANT), async {
        let keys = vec![process_key("tb_db_a"), process_key("tb_db_b")];
        with_keys(&url, keys.clone(), |teams| async move {
            for (team, id) in teams.iter().zip([1, 2]) {
                tenancy::run(team, async {
                    create_tables().await;
                    let key = &team.0;
                    for sql in [
                        format!("INSERT INTO projects (id, tenant_id, slug) VALUES ({id}, '{key}', 'site')"),
                        format!(
                            "INSERT INTO notes (id, tenant_id, project_id, slug) VALUES ({id}, '{key}', {id}, 'about')"
                        ),
                    ] {
                        execute(&sql).await;
                    }
                })
                .await
                .unwrap();
            }
            for (key, id) in keys.iter().zip([1, 2]) {
                assert_ok(&app, key, "/notes/by-slug/about", &format!("note {id} of {key}")).await;
                assert_ok(
                    &app,
                    key,
                    "/projects/site/notes/about",
                    &format!("project {id} of {key}, note {id} of {key}"),
                )
                .await;
                assert_status(&app, key, "/bound/site/tags/red", 500).await;
            }
            assert_status(&app, &keys[0], "/notes/2", 404).await;
        })
        .await;
    })
    .await;
}
