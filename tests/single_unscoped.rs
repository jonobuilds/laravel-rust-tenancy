//! What the framework's own query helpers read and link in single-database mode: every tenant's
//! rows, as `docs/single-database.md` warns, and the forms it recommends instead. If the framework
//! gains scoping of its own, this fails, and the warnings can go.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::{BelongsToMany, HasMany, ModelList as _, Relation as _, model};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::{Mode, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

#[model(hooks)]
pub struct Project {
    pub id: i64,
    pub tenant_id: String,
    #[has_many]
    pub tasks: HasMany<Task>,
    #[belongs_to_many]
    pub labels: BelongsToMany<Label>,
}
belongs_to_tenant!(Project, tenant_id);

#[model(hooks)]
pub struct Task {
    pub id: i64,
    pub tenant_id: String,
    pub project_id: i64,
    pub done: bool,
}
belongs_to_tenant!(Task, tenant_id);

#[model(hooks)]
pub struct Label {
    pub id: i64,
    pub tenant_id: String,
}
belongs_to_tenant!(Label, tenant_id);

fn central() -> String {
    format!("{PREFIX}{}", process_key("unscoped"))
}

fn app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central()), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

fn ids(tasks: &[Task]) -> Vec<i64> {
    let mut ids: Vec<i64> = tasks.iter().map(|task| task.id).collect();
    ids.sort_unstable();
    ids
}

/// Sums, averages, minimums and maximums over related rows, new in Laravel Rust 0.6: as the counts
/// do, they add up every tenant's rows, unless the relation is given the tenant.
async fn aggregates_reach_every_tenant() {
    let projects = || Project::for_tenant().unwrap().order_by(Project::id);
    let project = projects()
        .with_sum(Project::tasks, Task::id)
        .with_avg(Project::tasks, Task::id)
        .with_min(Project::tasks, Task::id)
        .with_max(Project::tasks, Task::id)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(project.tasks.sum(Task::id), 21);
    assert_eq!(project.tasks.avg(Task::id), Some(10.5));
    assert_eq!(project.tasks.min(Task::id), Some(10));
    assert_eq!(project.tasks.max(Task::id), Some(11));
    let mut project = projects().first().await.unwrap().unwrap();
    project.load_sum(Project::tasks, Task::id).await.unwrap();
    assert_eq!(project.tasks.sum(Task::id), 21);

    let ours = Project::tasks.query(|tasks| tasks.filter(Task::tenant_id.eq("acme")));
    let project = projects()
        .with_sum(ours, Task::id)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(project.tasks.sum(Task::id), 10);
    // The rows the query starts from are the tenant's.
    let own = Task::for_tenant().unwrap().sum(Task::id).await.unwrap();
    assert_eq!(own, Some(10));
}

#[laravel::test(app = app)]
async fn framework_query_helpers_reach_every_tenant(_app: Application) {
    let Some(url) = database_url("framework_query_helpers_reach_every_tenant") else {
        return;
    };
    Box::pin(with_database(&url, &central(), async {
        for sql in [
            "CREATE TABLE projects (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL)",
            "CREATE TABLE tasks (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
             project_id BIGINT NOT NULL, done BOOLEAN NOT NULL)",
            "CREATE TABLE labels (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL)",
            "CREATE TABLE label_project (label_id BIGINT NOT NULL, project_id BIGINT NOT NULL)",
            "INSERT INTO projects VALUES (1, 'acme'), (2, 'acme'), (3, 'globex')",
            // Globex's task 11 names Acme's project 1, and its task 12 Acme's project 2.
            "INSERT INTO tasks VALUES (10, 'acme', 1, FALSE), (11, 'globex', 1, FALSE), \
             (12, 'globex', 2, FALSE)",
            "INSERT INTO labels VALUES (20, 'acme'), (21, 'globex')",
        ] {
            execute(sql).await;
        }

        // `eq_if_some(None)` is no condition at all: outside a tenant, everyone's rows.
        let by_key = || Task::query().filter(Task::tenant_id.eq_if_some(tenancy::current_key()));
        assert_eq!(ids(&by_key().get().await.unwrap()), [10, 11, 12]);
        assert!(Task::for_tenant().is_err());

        Box::pin(tenancy::run(&Team("acme".into()), async {
            assert_eq!(ids(&by_key().get().await.unwrap()), [10]);

            // Eager loads: `for_tenant()` filters the projects, and nothing filters the tasks.
            let open = || Task::done.eq(false);
            let projects = || Project::for_tenant().unwrap().order_by(Project::id);
            let loaded = projects()
                .with_where(Project::tasks, open())
                .get()
                .await
                .unwrap();
            assert_eq!(ids(&loaded[0].tasks), [10, 11]);
            let required = projects()
                .with_required(Project::tasks)
                .get()
                .await
                .unwrap();
            assert_eq!(required.len(), 2, "project 2 has only Globex's task");
            assert_eq!(ids(&required[1].tasks), [12]);
            let required = projects()
                .with_required_where(Project::tasks, open())
                .get()
                .await
                .unwrap();
            assert_eq!(required.len(), 2);
            let mut project = projects().first().await.unwrap().unwrap();
            project.load_where(Project::tasks, open()).await.unwrap();
            assert_eq!(ids(&project.tasks), [10, 11]);

            // Counts, too.
            let counted = projects().with_count(Project::tasks).get().await.unwrap();
            assert_eq!(counted[0].tasks.count(), 2);
            let mut project = projects().first().await.unwrap().unwrap();
            project.load_count(Project::tasks).await.unwrap();
            assert_eq!(project.tasks.count(), 2);
            let mut project = projects().first().await.unwrap().unwrap();
            project.load_missing(Project::tasks).await.unwrap();
            assert_eq!(ids(&project.tasks), [10, 11]);

            Box::pin(aggregates_reach_every_tenant()).await;

            // With the tenant in the condition.
            let ours = || Task::tenant_id.eq("acme");
            let counted = projects()
                .with_count_where(Project::tasks, ours())
                .get()
                .await
                .unwrap();
            assert_eq!(counted[0].tasks.count(), 1);
            let loaded = projects()
                .with_where(Project::tasks, ours())
                .get()
                .await
                .unwrap();
            assert_eq!(ids(&loaded[0].tasks), [10]);
            assert!(loaded[1].tasks.is_empty());
            let required = projects()
                .with_required_where(Project::tasks, ours())
                .get()
                .await
                .unwrap();
            assert_eq!(required.len(), 1);
            project.load_where(Project::tasks, ours()).await.unwrap();
            assert_eq!(ids(&project.tasks), [10]);

            // Linking: any key goes into the join table.
            let changes = project.labels().attach_missing([20, 21]).await.unwrap();
            assert_eq!(changes.attached, [20, 21]);
            project.labels().sync(Vec::<i64>::new()).await.unwrap();
            // With the keys read through the tenant first.
            let ours = Label::for_tenant()
                .unwrap()
                .filter(Label::id.is_in([20, 21]))
                .get()
                .await
                .unwrap();
            let changes = project.labels().attach_missing(ours.keys()).await.unwrap();
            assert_eq!(changes.attached, [20]);
        }))
        .await
        .unwrap();
    }))
    .await;
}
