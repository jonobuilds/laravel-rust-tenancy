//! Route handlers. Central handlers run with no tenant; tenant handlers run inside the tenant
//! that `InitializeTenancy` resolved from the subdomain.

use laravel::container::Inject;
use laravel::http::Json;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::{TenancyError, TenantKey, Tenants, tenancy};
use serde::Deserialize;

use crate::models::{Project, Team};

/// `GET http://localhost:8000/`: the central landing page, listing every team. Each team's link
/// is on its own host, built from `APP_URL` by `urls::to`: `acme.localhost:8000`, or behind
/// Laravel Herd (`APP_URL=http://saas.test`), `acme.saas.test`. The same helper works in queued
/// jobs and commands, which have no request to take a host from.
pub async fn landing() -> laravel::Result<String> {
    let teams = Team::query().order_by("slug").get().await?;
    let mut page = String::from("Teams:\n");
    for team in teams {
        let url = laravel_rust_tenancy::urls::to(&team, "/projects")?;
        page.push_str(&format!("- {} at {url}\n", team.name));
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
/// finishes, requests for the team get `503`. If provisioning fails part-way, the row stays and
/// the team stays unavailable; `tenants:migrate --tenant=…`, or the `ProvisionTenant` job,
/// carries on from where it stopped.
///
/// `Tenants::provision_from_pending` takes a pending database when the pool has one (renamed to
/// the team's), and otherwise creates one as `Tenants::provision` does. Either way it never
/// adopts a database that exists. When the slug's
/// database is already there (an earlier team with the slug was deleted without deprovisioning
/// it first), the signup is refused with `409`, the new row is removed, and the old database is
/// left alone for an operator (`tenants:drop-database --orphan`).
///
/// Busy applications dispatch `ProvisionTenant` instead, and answer straight away.
pub async fn signup(
    tenants: Inject<Tenants>,
    Json(input): Json<NewTeam>,
) -> laravel::Result<String> {
    // Validate the slug as a tenant key before it's stored. A reserved name (`www`, `admin`, …,
    // `TenancyConfig::reserved_keys`) is a validation error, not a missing tenant.
    let slug = TenantKey::parse(&input.slug).map_err(|error| {
        match error.downcast_ref::<TenancyError>() {
            Some(TenancyError::ReservedKey { key }) => {
                laravel::abort_with(422, format!("the slug `{key}` is reserved; choose another"))
            }
            _ => error,
        }
    })?;
    let team = Team::create()
        .slug(slug.to_string())
        .name(input.name)
        .await?;
    // From the pending pool when it's on and has one; otherwise created and migrated now.
    match tenants.provision_from_pending(&team).await {
        Ok(report) => Ok(format!("signed up {}: {report}\n", team.slug)),
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(TenancyError::DatabaseExists { .. })
            ) =>
        {
            Team::query().filter(Team::id.eq(team.id)).delete().await?;
            Err(laravel::abort_with(
                409,
                format!("the slug `{slug}` can't be used yet; choose another"),
            ))
        }
        Err(error) => Err(error),
    }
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
    // To this team's channel only: `private-tenant.{team}.projects`.
    // The project exists either way: a broadcast that can't be published is reported, not
    // returned as the request's error. The report is logged inside the team's `tenant` span, so
    // it carries the team's key.
    let created = crate::events::ProjectCreated {
        project_id: project.id,
    };
    if let Err(error) = created.dispatch().await {
        laravel::report(error);
    }
    Ok(format!(
        "created project {} ({})\n",
        project.id, project.name
    ))
}

/// `GET http://{team}.localhost:8000/settings`: this team's name for the app and its email
/// sender, from the package's per-tenant settings, or the configured `APP_NAME` and
/// `MAIL_FROM_ADDRESS` until the team sets its own.
pub async fn settings() -> laravel::Result<String> {
    let name = laravel_rust_tenancy::settings::app_name().await?;
    let from = laravel_rust_tenancy::settings::mail_from().await?;
    Ok(format!("app name: {name}\nmail from: {from}\n"))
}

/// The input to [`update_settings`].
#[derive(Deserialize, laravel::validation::Validate)]
pub struct NewSettings {
    pub app_name: String,
    pub mail_from: Option<String>,
}

/// `POST http://{team}.localhost:8000/settings` with `{"app_name": "…", "mail_from": "…"}`: set
/// this team's settings. Only this team's: the scope decides whose they are. A real app would
/// check that the user may change them.
pub async fn update_settings(Json(input): Json<NewSettings>) -> laravel::Result<String> {
    laravel_rust_tenancy::settings::set_app_name(&input.app_name).await?;
    if let Some(address) = input.mail_from {
        laravel_rust_tenancy::settings::set_mail_from(&address, None).await?;
    }
    settings().await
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

/// `GET http://{team}.localhost:8000/share`: a link to [`shared`] signed for this team. The
/// signature covers the scheme and host, so behind a proxy that terminates HTTPS the app must
/// trust the proxy (`TRUSTED_PROXIES`) for the link to say `https`.
pub async fn share() -> laravel::Result<String> {
    let url = laravel_rust_tenancy::signed::signed_route(shared, Vec::<(&str, &str)>::new())?;
    Ok(format!("{url}\n"))
}

/// `GET http://{team}.localhost:8000/shared?_tenant=…&signature=…`: opens only with a link
/// [`share`] signed for this team.
pub async fn shared() -> laravel::Result<String> {
    let team = tenancy::current::<Team>()?;
    Ok(format!("shared by {}\n", team.name))
}

/// `GET http://{team}.localhost:8000/export`: write this team's projects to a CSV file in its
/// own directory of the `local` disk (`storage/app/private/tenants/{team}/exports/…`), and say
/// where. Another team's export never lands there: paths are built from the validated key.
pub async fn export() -> laravel::Result<String> {
    let projects = Project::for_tenant()?.order_by("id").get().await?;
    let mut csv = String::from("id,name\n");
    for project in projects {
        csv.push_str(&format!("{},{}\n", project.id, project.name));
    }
    let disk = laravel_rust_tenancy::storage::disk("local")?;
    disk.put("exports/projects.csv", csv).await?;
    Ok(format!(
        "wrote {}\n",
        laravel_rust_tenancy::storage::path("exports/projects.csv")?
    ))
}

/// `POST http://{team}.localhost:8000/tenant/broadcasting/auth`: Echo's subscription check for
/// this team's channels. `AuthorizeTenantChannels`, in front of it, refuses any channel that
/// isn't this team's; here every visitor to the team's host may listen, as the example has no
/// logins. A real application checks the signed-in user.
pub fn tenant_channels() -> laravel::broadcast::Channels {
    let mut channels = laravel::broadcast::Channels::default();
    channels.private(
        &laravel_rust_tenancy::broadcast::pattern("projects"),
        || async { true },
    );
    channels
}
