//! The example's own tests, using `laravel-rust-tenancy`'s `testing` feature.
//!
//! They need the example's `.env` and a migrated central database (`cargo run -- migrate`), as in
//! the README. Each test creates the tenant databases it uses and drops them afterwards.

use std::num::NonZeroUsize;

use laravel::Application;
use laravel::db::col;
use laravel::testing::MakesHttpRequests as _;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::TenantFinder;
use laravel_rust_tenancy::testing::{as_tenant, with_tenant_database};
use laravel_rust_tenancy::{Tenant, TenantKey};

use app::models::{Project, Team};
use app::tenants::Teams;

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
    // database is created for this test only. The `Team` model stores its database identity,
    // so it's provisioned as itself (not a stand-in type), which records the identity on its
    // row, and loaded again afterwards, as a request loads it.
    let team = acme().await;

    Box::pin(with_tenant_database(&team, async {
        as_tenant(&acme().await, Project::create().name("Anvil"))
            .await
            .unwrap()
            .unwrap();

        app.get("http://acme.localhost/projects")
            .await
            .assert_status(200)
            .assert_see("Acme's projects")
            .assert_see("Anvil");
        app.get("http://umbrella.localhost/projects")
            .await
            .assert_status(404);
    }))
    .await
    .unwrap();
}

/// The `acme` team's row, as it is now.
async fn acme() -> Team {
    Teams
        .find(&TenantKey::parse("acme").unwrap())
        .await
        .unwrap()
        .expect("the example's migration adds acme")
}

/// The finder this example wrote by hand before `tenant_finder!`, kept to check the macro.
struct HandWrittenTeams;

impl TenantFinder for HandWrittenTeams {
    type Tenant = Team;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
        Team::query()
            .filter(col("slug").eq(key.as_str().to_owned()))
            .first()
            .await
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Team>> {
        let after = after.map_or_else(String::new, |key| key.as_str().to_owned());
        Team::query()
            .filter(col("slug").gt(after))
            .order_by("slug")
            .limit(u64::try_from(limit.get()).unwrap_or(u64::MAX))
            .get()
            .await
    }
}

fn slugs(teams: &[Team]) -> Vec<String> {
    teams.iter().map(|team| team.slug.clone()).collect()
}

/// `tenant_finder!(pub Teams, Team, slug)` finds and walks exactly what the hand-written finder
/// did, against the central database's teams.
#[laravel::test(app = create)]
async fn the_generated_finder_matches_the_hand_written_one(_app: Application) {
    let key = |key: &str| TenantKey::parse(key).unwrap();
    for slug in ["acme", "globex", "initech"] {
        let generated = Teams.find(&key(slug)).await.unwrap();
        let by_hand = HandWrittenTeams.find(&key(slug)).await.unwrap();
        assert_eq!(
            generated.map(|team| (team.id, team.slug, team.name)),
            by_hand.map(|team| (team.id, team.slug, team.name)),
            "{slug}"
        );
    }

    let one = NonZeroUsize::new(1).unwrap();
    let many = NonZeroUsize::new(100).unwrap();
    for (after, limit) in [
        (None, one),
        (None, many),
        (Some(key("acme")), one),
        (Some(key("acme")), many),
        (Some(key("zzz")), many),
    ] {
        let generated = Teams.chunk(after.as_ref(), limit).await.unwrap();
        let by_hand = HandWrittenTeams.chunk(after.as_ref(), limit).await.unwrap();
        assert_eq!(slugs(&generated), slugs(&by_hand), "{after:?} {limit}");
    }
    assert_eq!(
        slugs(&Teams.chunk(None, many).await.unwrap())[..2],
        ["acme", "globex"]
    );
}
