//! Which row of a route's parent model a `TenantBound` child is scoped to: the current tenant's,
//! when a request works in two tenants' databases, and none when the parent hides its tenant.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::http::Request;
use laravel::model::{Column, HasMany, Hooks, model};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::{BelongsToTenant, TenantBound, TenantModel};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenantKey, belongs_to_tenant, tenancy, tenant_model};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

/// A tenant's own table with a database per tenant, with no tenant column.
#[model]
pub struct Folder {
    pub id: i64,
    pub slug: String,
    #[has_many]
    pub notes: HasMany<Note>,
}

tenant_model!(Folder);

/// Implements the traits by hand, so nothing registers it as a tenant model.
#[model(hooks)]
pub struct Binder {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many]
    pub notes: HasMany<Note>,
}

impl TenantModel for Binder {
    fn unscoped() -> laravel::db::Builder<Self> {
        Self::query()
    }

    fn for_tenant() -> laravel::Result<laravel::db::Builder<Self>> {
        Self::tenant_rows()
    }
}

impl BelongsToTenant for Binder {
    const TENANT_COLUMN: Column<Self, String> = Self::tenant_id;

    fn row_tenant(&self) -> &str {
        &self.tenant_id
    }
}

impl Hooks for Binder {}

#[model(hooks)]
pub struct Note {
    pub id: i64,
    pub tenant_id: String,
    pub folder_id: i64,
    pub binder_id: i64,
    pub slug: String,
}

belongs_to_tenant!(Note, tenant_id);

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            route.get(
                "/binders/{binder:slug}/notes/{note:slug}",
                |TenantBound(note): TenantBound<Note>| async move { format!("note {}", note.id) },
            );
            // The current tenant's note, then that of the tenant the header names.
            route.get(
                "/folders/{folder:slug}/notes/{note:slug}",
                |request: Request| async move {
                    let here = TenantBound::<Note>::load(&request).await?;
                    let other = Team(request.header("x-other").unwrap().to_owned());
                    let there = tenancy::run(&other, TenantBound::<Note>::load(&request)).await??;
                    laravel::Result::<String>::Ok(format!("{} {}", here.id, there.id))
                },
            );
        });
}

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("tp_{test}")))
}

fn app_in(test: &str, mode: Mode) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared(test)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

const TABLES: [&str; 3] = [
    "CREATE TABLE folders (id BIGINT PRIMARY KEY, slug TEXT NOT NULL)",
    "CREATE TABLE binders (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL)",
    "CREATE TABLE notes (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
     folder_id BIGINT NOT NULL, binder_id BIGINT NOT NULL, slug TEXT NOT NULL)",
];

fn switch_app() -> Application {
    app_in("switch", Mode::Database)
}

/// Folder 1 is `inbox` for the first tenant and `archive` for the second, so the second lookup
/// has to find its own.
#[laravel::test(app = switch_app)]
async fn a_request_in_two_tenants_finds_each_ones_own_parent(app: Application) {
    let Some(url) = database_url("a_request_in_two_tenants_finds_each_ones_own_parent") else {
        return;
    };
    with_database(&url, &shared("switch"), async {
        let keys = vec![process_key("tp_a"), process_key("tp_b")];
        with_keys(&url, keys.clone(), |teams| async move {
            for (team, inbox) in teams.iter().zip([1, 2]) {
                let archive = 3 - inbox;
                let key = &team.0;
                tenancy::run(team, async {
                    for sql in TABLES {
                        execute(sql).await;
                    }
                    execute(&format!(
                        "INSERT INTO folders VALUES ({inbox}, 'inbox'), ({archive}, 'archive')"
                    ))
                    .await;
                    execute(&format!(
                        "INSERT INTO notes VALUES ({inbox}0, '{key}', {inbox}, 0, 'todo'), \
                         ({archive}5, '{key}', {archive}, 0, 'todo')"
                    ))
                    .await;
                })
                .await
                .unwrap();
            }
            let response = app
                .get("/folders/inbox/notes/todo")
                .header("x-tenant", &keys[0])
                .header("x-other", &keys[1])
                .await;
            assert_eq!(response.text(), "10 20");
        })
        .await;
    })
    .await;
}

fn hand_written_app() -> Application {
    app_in("hand_written", Mode::SingleDatabase)
}

/// A known limit: the package can't know that a model it wasn't told of has a tenant column. The
/// child is still the tenant's own or a 404, never another tenant's.
#[laravel::test(app = hand_written_app)]
async fn a_hand_written_tenant_parent_never_gives_another_tenants_child(app: Application) {
    let Some(url) = database_url("a_hand_written_tenant_parent_never_gives_another_tenants_child")
    else {
        return;
    };
    with_database(&url, &shared("hand_written"), async {
        for sql in TABLES {
            execute(sql).await;
        }
        // Both have a binder `red`; only Acme has a `blue` one.
        execute(
            "INSERT INTO binders VALUES (1, 'globex', 'red'), (2, 'acme', 'red'), \
             (3, 'acme', 'blue')",
        )
        .await;
        execute(
            "INSERT INTO notes VALUES (1, 'globex', 0, 1, 'x'), (2, 'acme', 0, 2, 'x'), \
             (3, 'acme', 0, 3, 'x')",
        )
        .await;
        let get = |path: &str| app.get(path).header("x-tenant", "acme");
        get("/binders/blue/notes/x").await.assert_see("note 3");
        // The binder found first is Globex's, on some databases, and its note isn't Acme's.
        let response = get("/binders/red/notes/x").await;
        let found = (response.status().as_u16(), response.text());
        assert!(
            found.0 == 404 || found == (200, "note 2".into()),
            "{found:?}"
        );
    })
    .await;
}
