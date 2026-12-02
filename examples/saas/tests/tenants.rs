//! The example's own tests, using `laravel-rust-tenancy`'s `testing` feature.
//!
//! They need the example's `.env` and a migrated central database (`cargo run -- migrate`), as in
//! the README. Each test creates the tenant databases it uses and drops them afterwards.

use laravel::Application;
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::Tenant;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::testing::{as_tenant, with_tenant_database};

use app::models::Project;

fn create() -> Application {
    app::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .create()
}

/// A tenant for tests. The package works with any `Tenant`, not only the `Team` model.
#[derive(Clone)]
struct TestTeam(String);

impl Tenant for TestTeam {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

/// A key unique to this test and this run, so tests never share a database.
fn team(name: &str) -> TestTeam {
    TestTeam(format!("test_{name}_{}", std::process::id()))
}

async fn project_names(team: &TestTeam) -> Vec<String> {
    as_tenant(team, async {
        Project::for_tenant()?
            .order_by("id")
            .get()
            .await
            .map(|projects| projects.into_iter().map(|project| project.name).collect())
    })
    .await
    .unwrap()
    .unwrap()
}

#[laravel::test(app = create)]
async fn each_team_keeps_its_projects_in_its_own_database(_app: Application) {
    let (one, two) = (team("one"), team("two"));

    Box::pin(with_tenant_database(&one, async {
        Box::pin(with_tenant_database(&two, async {
            as_tenant(&one, Project::create().name("Rocket skates"))
                .await
                .unwrap()
                .unwrap();
            as_tenant(&two, Project::create().name("Doomsday device"))
                .await
                .unwrap()
                .unwrap();

            assert_eq!(project_names(&one).await, ["Rocket skates"]);
            assert_eq!(project_names(&two).await, ["Doomsday device"]);
        }))
        .await
        .unwrap();
    }))
    .await
    .unwrap();
}

#[laravel::test(app = create)]
async fn the_projects_route_serves_the_requested_team(app: Application) {
    // `acme` is a team in the central database, from the example's migration. Its tenant
    // database is created for this test only.
    let acme = TestTeam("acme".into());

    Box::pin(with_tenant_database(&acme, async {
        as_tenant(&acme, Project::create().name("Anvil"))
            .await
            .unwrap()
            .unwrap();

        app.get("http://acme.localhost/projects")
            .await
            .assert_status(200)
            .assert_see("Acme's projects")
            .assert_see("Anvil");
        app.get("http://initech.localhost/projects")
            .await
            .assert_status(404);
    }))
    .await
    .unwrap();
}
