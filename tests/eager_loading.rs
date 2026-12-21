//! Eager loading onto models you already hold (`load`, `load_missing`, `load_count`), in
//! database-per-tenant mode, with models from two tenants' connections in one list.
//!
//! Before `laravel-rust` 0.4, these loaders read the whole list from the first model's
//! connection, so a list holding both tenants' models gave the second tenant's models the first
//! tenant's records whenever their keys matched. 0.4 queries each model's own connection. With
//! the package, a query on a tenant's connection outside that tenant's scope is refused, so a
//! mixed list fails closed: the load is an error and no model holds another tenant's records.
//! Inside its own tenant's scope, each tenant's list loads its own records.
//!
//! On the driver `TENANCY_TEST_DRIVER` selects; skips without `TENANCY_TEST_DATABASE_URL`, except
//! on SQLite.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::{HasMany, ModelList as _, model};
use laravel_rust_tenancy::{TenancyError, tenancy, tenant_model};
use support::{
    Team, database_app, database_url, execute, process_key, url_or_unreachable, with_keys,
};

#[model]
pub struct Project {
    pub id: i64,
    pub name: String,
    #[has_many]
    pub tasks: HasMany<Task>,
}

tenant_model!(Project);

#[model]
pub struct Task {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
}

tenant_model!(Task);

fn app() -> Application {
    database_app(&url_or_unreachable(), |_| {})
}

async fn as_tenant<F: Future>(key: &str, work: F) -> F::Output {
    Box::pin(tenancy::run(&Team(key.into()), work))
        .await
        .unwrap()
}

/// Both tenants have project 1 with task 1, named after the tenant: the keys collide.
async fn seed(key: &str) {
    as_tenant(key, async {
        execute("CREATE TABLE projects (id BIGINT PRIMARY KEY, name TEXT NOT NULL)").await;
        execute(
            "CREATE TABLE tasks (id BIGINT PRIMARY KEY, project_id BIGINT NOT NULL, title TEXT NOT NULL)",
        )
        .await;
        execute(&format!("INSERT INTO projects (id, name) VALUES (1, '{key} project')")).await;
        execute(&format!(
            "INSERT INTO tasks (id, project_id, title) VALUES (1, 1, '{key} task'), (2, 1, '{key} second task')"
        ))
        .await;
    })
    .await;
}

async fn projects_of(key: &str) -> Vec<Project> {
    as_tenant(key, async { Project::query().get().await.unwrap() }).await
}

/// The task titles each project holds, where its tasks are loaded.
fn loaded_titles(projects: &[Project]) -> Vec<(String, Option<Vec<String>>)> {
    projects
        .iter()
        .map(|project| {
            let titles = project.tasks.is_loaded().then(|| {
                let mut titles: Vec<String> = project
                    .tasks
                    .iter()
                    .map(|task| task.title.clone())
                    .collect();
                titles.sort();
                titles
            });
            (project.name.clone(), titles)
        })
        .collect()
}

/// No project holds a task of another tenant's.
fn assert_unmixed(projects: &[Project]) {
    for (name, titles) in loaded_titles(projects) {
        let tenant = name.trim_end_matches(" project");
        for title in titles.unwrap_or_default() {
            assert!(
                title.starts_with(&format!("{tenant} ")),
                "{name} holds {title}: another tenant's record"
            );
        }
    }
}

fn assert_refused(result: &laravel::Result<()>, context: &str) {
    let error = result.as_ref().expect_err(&format!(
        "{context}: a load across two tenants' connections succeeded"
    ));
    assert!(
        matches!(
            error.downcast_ref::<TenancyError>(),
            Some(
                TenancyError::TenantConnectionOutsideScope { .. }
                    | TenancyError::ScopeConnectionMismatch { .. }
            )
        ),
        "{context}: {error}"
    );
}

#[laravel::test(app = app)]
async fn eager_loading_a_list_from_two_tenants_never_mixes_their_records(_app: Application) {
    let Some(url) = database_url("eager_loading_a_list_from_two_tenants_never_mixes_their_records")
    else {
        return;
    };
    let keys = vec![process_key("eager_a"), process_key("eager_b")];
    with_keys(&url, keys.clone(), |_| async {
        let (a, b) = (keys[0].as_str(), keys[1].as_str());
        seed(a).await;
        seed(b).await;

        // Each tenant's own list, in its own scope, loads its own records.
        for key in [a, b] {
            let mut projects = projects_of(key).await;
            as_tenant(key, async { projects.load(Project::tasks).await.unwrap() }).await;
            assert_eq!(
                loaded_titles(&projects),
                [(
                    format!("{key} project"),
                    Some(vec![format!("{key} second task"), format!("{key} task")])
                )]
            );
        }

        // One list holding both tenants' project 1, in either order, loaded in either tenant's
        // scope or centrally: refused, and no project holds the other tenant's tasks.
        for (first, second) in [(a, b), (b, a)] {
            for scope in [Some(a), Some(b), None] {
                let context = format!("[{first}, {second}] in {scope:?}");

                let mut mixed = projects_of(first).await;
                mixed.extend(projects_of(second).await);
                let loaded = match scope {
                    Some(key) => as_tenant(key, async { mixed.load(Project::tasks).await }).await,
                    None => tenancy::central(async { mixed.load(Project::tasks).await }).await,
                };
                assert_refused(&loaded, &format!("load {context}"));
                assert_unmixed(&mixed);

                let mut mixed = projects_of(first).await;
                mixed.extend(projects_of(second).await);
                let loaded = match scope {
                    Some(key) => {
                        as_tenant(key, async { mixed.load_missing(Project::tasks).await }).await
                    }
                    None => {
                        tenancy::central(async { mixed.load_missing(Project::tasks).await }).await
                    }
                };
                assert_refused(&loaded, &format!("load_missing {context}"));
                assert_unmixed(&mixed);

                let mut mixed = projects_of(first).await;
                mixed.extend(projects_of(second).await);
                let counted = match scope {
                    Some(key) => {
                        as_tenant(key, async { mixed.load_count(Project::tasks).await }).await
                    }
                    None => {
                        tenancy::central(async { mixed.load_count(Project::tasks).await }).await
                    }
                };
                assert_refused(&counted, &format!("load_count {context}"));
            }
        }
    })
    .await;
}
