//! Route handlers. Central handlers run with no tenant; tenant handlers run inside the tenant
//! that `InitializeTenancy` resolved from the subdomain.

use laravel::container::Inject;
use laravel::http::Json;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::{TenantKey, Tenants, tenancy};
use serde::Deserialize;

use crate::models::{Project, Team};

/// `GET http://localhost:8000/`: the central landing page, listing every team.
pub async fn landing() -> laravel::Result<String> {
    let teams = Team::query().order_by("slug").get().await?;
    let mut page = String::from("Teams:\n");
    for team in teams {
        page.push_str(&format!(
            "- {} at http://{}.localhost:8000/projects\n",
            team.name, team.slug
        ));
    }
    Ok(page)
}

/// The input to [`signup`].
#[derive(Deserialize, laravel::validation::Validate)]
pub struct NewTeam {
    pub slug: String,
    pub name: String,
}

/// `POST http://localhost:8000/signup` with `{"slug": "…", "name": "…"}`: create a team's row in
/// the central database and provision its own database in one call. Until provisioning
/// finishes, requests for the team get `503`. If provisioning fails, the row stays and the team
/// stays unavailable; provisioning again (here, `tenants:create-database --migrate`, or the
/// `ProvisionTenant` job) carries on from where it stopped.
///
/// Busy applications dispatch `ProvisionTenant` instead, and answer straight away.
pub async fn signup(
    tenants: Inject<Tenants>,
    Json(input): Json<NewTeam>,
) -> laravel::Result<String> {
    // Validate the slug as a tenant key before it's stored.
    let slug = TenantKey::parse(&input.slug)?;
    let team = Team::create()
        .slug(slug.to_string())
        .name(input.name)
        .await?;
    let report = tenants.provision(&team).await?;
    Ok(format!("signed up {}: {report}\n", team.slug))
}

/// `GET http://{team}.localhost:8000/projects`: this team's projects, from its own database.
pub async fn projects() -> laravel::Result<String> {
    let team = tenancy::current::<Team>()?;
    let projects = Project::for_tenant()?.order_by("id").get().await?;
    let mut page = format!("{}'s projects:\n", team.name);
    for project in projects {
        page.push_str(&format!("- {}\n", project.name));
    }
    Ok(page)
}

/// The input to [`create_project`].
#[derive(Deserialize, laravel::validation::Validate)]
pub struct NewProject {
    pub name: String,
}

/// `POST http://{team}.localhost:8000/projects` with `{"name": "…"}`: create a project in this
/// team's database.
pub async fn create_project(Json(input): Json<NewProject>) -> laravel::Result<String> {
    let project = Project::create().name(input.name).await?;
    Ok(format!(
        "created project {} ({})\n",
        project.id, project.name
    ))
}

/// `GET http://{team}.localhost:8000/visits`: a counter in the default cache store, which is
/// a `TenantStore`, so each team counts its own visits under the same key.
pub async fn visits() -> laravel::Result<String> {
    let count = laravel::cache::manager()
        .default_store()?
        .increment_or_add("visits", 1, 1.days())
        .await?;
    Ok(format!("visits to this team: {count}\n"))
}
