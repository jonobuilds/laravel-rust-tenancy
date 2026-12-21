//! Laravel Rust 0.4's Precognition (live validation) on tenant routes: `unique` and `exists`
//! rules query the tenant's data.
//!
//! A Precognition request runs the handler's extractors, `Valid<T>` included, inside the route's
//! middleware, so inside `InitializeTenancy`'s scope. The rules query the default connection: the
//! tenant's database in database-per-tenant mode, and the shared database in single-database
//! mode, where they need a `tenant_id` filter (as the single-database guide shows), or they check
//! every tenant's rows. The unfiltered route pins that.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::http::Request;
use laravel::model::model;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{DatabaseRules, Rule, Rules, Valid, Validate, ValidatesRequest};
use laravel_rust_tenancy::middleware::InitializeTenancy;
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
}

belongs_to_tenant!(Project, tenant_id);

/// A new project: its slug must be new and its parent must exist, among the tenant's projects.
#[derive(serde::Deserialize, Validate)]
struct StoreProject {
    #[validate(required)]
    slug: String,
    #[validate(required)]
    parent: i64,
}

impl ValidatesRequest for StoreProject {
    async fn authorize(_request: &Request) -> laravel::Result<bool> {
        Ok(true)
    }

    async fn rules(&self, _request: &Request, rules: Rules) -> laravel::Result<Rules> {
        let tenant = tenancy::require_key()?;
        Ok(rules
            .field(
                "slug",
                (
                    Rule::required(),
                    Rule::unique(Project::slug).filter(Project::tenant_id.eq(tenant.clone())),
                ),
            )
            .field(
                "parent",
                (
                    Rule::required(),
                    Rule::exists(Project::id).filter(Project::tenant_id.eq(tenant)),
                ),
            ))
    }
}

/// The same, without the tenant filter.
#[derive(serde::Deserialize, Validate)]
struct StoreProjectUnfiltered {
    #[validate(required)]
    slug: String,
    #[validate(required)]
    parent: i64,
}

impl ValidatesRequest for StoreProjectUnfiltered {
    async fn authorize(_request: &Request) -> laravel::Result<bool> {
        Ok(true)
    }

    async fn rules(&self, _request: &Request, rules: Rules) -> laravel::Result<Rules> {
        Ok(rules
            .field("slug", (Rule::required(), Rule::unique(Project::slug)))
            .field("parent", (Rule::required(), Rule::exists(Project::id))))
    }
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            route
                .post(
                    "/projects",
                    |Valid(project): Valid<StoreProject>| async move { project.slug },
                )
                .precognitive();
            route
                .post(
                    "/unfiltered/projects",
                    |Valid(project): Valid<StoreProjectUnfiltered>| async move { project.slug },
                )
                .precognitive();
        });
}

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("precog_{test}")))
}

fn keys(test: &str) -> [String; 2] {
    [
        process_key(&format!("precog_{test}_a")),
        process_key(&format!("precog_{test}_b")),
    ]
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
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

async fn create_projects() {
    execute(
        "CREATE TABLE projects (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL)",
    )
    .await;
}

async fn insert_project(id: i64, tenant: &str, slug: &str) {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "INSERT INTO projects (id, tenant_id, slug) VALUES ($1, $2, $3)",
        ))
        .bind(id)
        .bind(tenant)
        .bind(slug)
        .statement()
        .await
        .unwrap();
}

/// Seeds tenant `a`'s project 10, `roadmap`, and tenant `b`'s project 20, `launch`.
async fn with_projects<F, Fut>(test: &str, mode: Mode, body: F)
where
    F: FnOnce([String; 2]) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &central(test), async {
        let keys = keys(test);
        if mode == Mode::SingleDatabase {
            create_projects().await;
            insert_project(10, &keys[0], "roadmap").await;
            insert_project(20, &keys[1], "launch").await;
            Box::pin(body(keys)).await;
        } else {
            with_keys(&url, keys.to_vec(), |teams| async move {
                for (team, (id, slug)) in teams.iter().zip([(10, "roadmap"), (20, "launch")]) {
                    tenancy::run(team, async {
                        create_projects().await;
                        insert_project(id, &team.0, slug).await;
                    })
                    .await
                    .unwrap();
                }
                Box::pin(body(keys)).await;
            })
            .await;
        }
    })
    .await;
}

/// A Precognition request: the fields that failed, or none.
async fn precognition(
    app: &Application,
    path: &str,
    tenant: &str,
    slug: &str,
    parent: i64,
) -> Vec<String> {
    let response = app
        .post(path)
        .header("x-tenant", tenant)
        .header("precognition", "true")
        .header("accept", "application/json")
        .json(serde_json::json!({ "slug": slug, "parent": parent }))
        .await;
    let status = response.status().as_u16();
    if status == 204 {
        return Vec::new();
    }
    assert_eq!(status, 422, "{}", response.text());
    let mut failed: Vec<String> = response.json()["errors"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    failed.sort();
    failed
}

async fn filtered(app: &Application, [a, b]: &[String; 2]) {
    // Each tenant's own slug is taken and its own project exists, only for that tenant.
    assert_eq!(
        precognition(app, "/projects", a, "roadmap", 10).await,
        ["slug"]
    );
    assert_eq!(
        precognition(app, "/projects", b, "roadmap", 20).await,
        Vec::<String>::new()
    );
    assert_eq!(
        precognition(app, "/projects", b, "launch", 10).await,
        ["parent", "slug"]
    );
    assert_eq!(
        precognition(app, "/projects", a, "launch", 10).await,
        Vec::<String>::new()
    );
}

fn per_tenant_app() -> Application {
    app("db", Mode::Database)
}

#[laravel::test(app = per_tenant_app)]
async fn precognition_rules_query_the_tenants_database_per_tenant_database(app: Application) {
    with_projects("db", Mode::Database, |keys| async move {
        filtered(&app, &keys).await;
        // Without the filter, each tenant's database still holds only its own rows.
        let [a, b] = &keys;
        assert_eq!(
            precognition(&app, "/unfiltered/projects", b, "roadmap", 20).await,
            Vec::<String>::new()
        );
        assert_eq!(
            precognition(&app, "/unfiltered/projects", b, "launch", 10).await,
            ["parent", "slug"]
        );
        assert_eq!(
            precognition(&app, "/unfiltered/projects", a, "roadmap", 10).await,
            ["slug"]
        );
    })
    .await;
}

fn single_app() -> Application {
    app("single", Mode::SingleDatabase)
}

#[laravel::test(app = single_app)]
async fn precognition_rules_need_the_tenant_filter_single_database(app: Application) {
    with_projects("single", Mode::SingleDatabase, |keys| async move {
        filtered(&app, &keys).await;
        // Without the filter, the rules see every tenant's rows: `a`'s slug is taken for `b`, and
        // `a`'s project counts as existing for `b`.
        let [_a, b] = &keys;
        assert_eq!(
            precognition(&app, "/unfiltered/projects", b, "roadmap", 10).await,
            ["slug"]
        );
    })
    .await;
}
