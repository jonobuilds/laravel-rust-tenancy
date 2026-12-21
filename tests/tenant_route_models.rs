//! A route's model outside the handler's arguments, in single-database mode: in a form's rules and
//! its authorisation. The framework's `request.bound()`, `request.model()` and
//! `#[validate(authorize(Policy::method, route))]` load the first row with the key, whichever
//! tenant owns it. `TenantBound::load` loads the current tenant's.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::must_use_candidate,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::auth::{Authenticatable, policy};
use laravel::hash::PasswordHash;
use laravel::http::Request;
use laravel::model::model;
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel::validation::{DatabaseRules, Rule, Rules, Valid, Validate, ValidatesRequest};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::{BelongsToTenant as _, TenantBound};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

/// Who submits the forms, through `acting_as`.
#[derive(Clone)]
pub struct Member;

impl Authenticatable for Member {
    type Id = i64;
    fn auth_id(&self) -> i64 {
        1
    }
    fn auth_password(&self) -> Option<&PasswordHash> {
        None
    }
    fn remember_token(&self) -> Option<&str> {
        None
    }
}

#[model(hooks)]
pub struct Note {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    /// Whether anyone in the tenant may edit it.
    pub open: bool,
}

belongs_to_tenant!(Note, tenant_id);

pub struct NotePolicy;

#[policy]
impl NotePolicy {
    /// Trusts whoever loaded the note.
    pub fn edit(_member: &Member, note: &Note) -> bool {
        note.open
    }

    /// Checks the note's tenant as well.
    pub fn edit_in_tenant(_member: &Member, note: &Note) -> bool {
        note.ensure_current_tenant().is_ok() && note.open
    }
}

/// Authorised by the framework, which loads the note itself.
#[derive(serde::Deserialize, Validate)]
#[validate(authorize(NotePolicy::edit, route))]
struct EditByRoute {
    #[validate(required)]
    slug: String,
}

/// The same, with the policy that checks the tenant.
#[derive(serde::Deserialize, Validate)]
#[validate(authorize(NotePolicy::edit_in_tenant, route))]
struct EditByRouteInTenant {
    #[validate(required)]
    slug: String,
}

/// Authorised with the tenant's note. Its slug must be new among the tenant's other notes.
#[derive(serde::Deserialize, Validate)]
struct EditNote {
    #[validate(required)]
    slug: String,
}

impl ValidatesRequest for EditNote {
    async fn authorize(request: &Request) -> laravel::Result<bool> {
        let note = TenantBound::<Note>::load(request).await?;
        request.authorize(NotePolicy::edit, &note).await?;
        Ok(true)
    }

    async fn rules(&self, request: &Request, rules: Rules) -> laravel::Result<Rules> {
        let note = TenantBound::<Note>::load(request).await?;
        let unique = Rule::unique(Note::slug).filter(Note::tenant_id.eq(note.tenant_id.clone()));
        Ok(rules.field("slug", (Rule::required(), unique.ignore(note.id))))
    }
}

/// The same rule, skipping the note that the framework finds by the route.
#[derive(serde::Deserialize, Validate)]
struct EditNoteIgnoringRoute {
    #[validate(required)]
    slug: String,
}

impl ValidatesRequest for EditNoteIgnoringRoute {
    async fn authorize(_request: &Request) -> laravel::Result<bool> {
        Ok(true)
    }

    async fn rules(&self, _request: &Request, rules: Rules) -> laravel::Result<Rules> {
        let unique = Rule::unique(Note::slug).filter(Note::tenant_id.eq(tenancy::require_key()?));
        Ok(rules.field(
            "slug",
            (Rule::required(), unique.ignore_route::<Note>("note")),
        ))
    }
}

/// Refuses everyone, so a request that gets this far responds 403.
#[derive(serde::Deserialize, Validate)]
struct Refused {
    #[validate(required)]
    slug: String,
}

impl ValidatesRequest for Refused {
    async fn authorize(_request: &Request) -> laravel::Result<bool> {
        Ok(false)
    }
}

const ACME: &str = "acme";
const GLOBEX: &str = "globex";

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route.get(
        "/central/notes/{note:slug}",
        |request: Request| async move {
            let error = TenantBound::<Note>::load(&request).await.unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&TenancyError::NoTenant));
            "refused"
        },
    );
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            // What each way of loading the route's note finds.
            route.get(
                "/framework/notes/{note:slug}",
                |request: Request| async move {
                    let bound: Note = request.bound().await?;
                    let named: Note = request.model("note").await?;
                    laravel::Result::<String>::Ok(format!("{} {}", bound.id, named.id))
                },
            );
            route.get("/notes/{note:slug}", |request: Request| async move {
                let note = TenantBound::<Note>::load(&request).await?;
                laravel::Result::<String>::Ok(note.id.to_string())
            });
            route.get("/keys/{note}", |request: Request| async move {
                let note = TenantBound::<Note>::load(&request).await?;
                laravel::Result::<String>::Ok(note.id.to_string())
            });
            route.get(
                "/copies/{source:slug}/{target}",
                |request: Request| async move {
                    let source = TenantBound::<Note>::load_as(&request, "source").await?;
                    let target = TenantBound::<Note>::load_as(&request, "target").await?;
                    laravel::Result::<String>::Ok(format!("{} {}", source.id, target.id))
                },
            );
            route.get("/switch/{note:slug}", |request: Request| async move {
                let here = TenantBound::<Note>::load(&request).await?;
                let there = tenancy::run(
                    &Team(GLOBEX.into()),
                    TenantBound::<Note>::load(&request),
                )
                .await??;
                let again = TenantBound::<Note>::load(&request).await?;
                laravel::Result::<String>::Ok(format!("{} {} {}", here.id, there.id, again.id))
            });

            // Forms after a `TenantBound` argument.
            macro_rules! form {
                ($path:literal, $form:ty) => {
                    route
                        .put(
                            $path,
                            |TenantBound(note): TenantBound<Note>, Valid(form): Valid<$form>| async move {
                                format!("{} {}", note.id, form.slug)
                            },
                        )
                        .precognitive();
                };
            }
            form!("/by-route/{note:slug}", EditByRoute);
            form!("/by-route-in-tenant/{note:slug}", EditByRouteInTenant);
            form!("/loaded/{note:slug}", EditNote);
            form!("/ignoring-route/{note:slug}", EditNoteIgnoringRoute);
            form!("/refused/{note}", Refused);
            // The form alone, without a `TenantBound` argument to reject first.
            route.put("/form-only/{note:slug}", |form: Valid<EditNote>| async move {
                form.0.slug
            });
        });
}

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("trm_{test}")))
}

fn app_for(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        |config| config.mode = Mode::SingleDatabase,
    )
    .with_routing(|routing, _config| {
        routing.routes(routes);
    })
    .create()
}

/// Globex's open note 3 and Acme's closed note 4 share the slug `about`. Globex also has note 5,
/// and Acme an open note 6 whose slug Globex has too.
async fn with_notes<Fut: Future<Output = ()>>(test: &str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        execute(
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL, \
             open BOOLEAN NOT NULL)",
        )
        .await;
        execute(
            "INSERT INTO notes (id, tenant_id, slug, open) VALUES (2, 'globex', 'draft', FALSE), \
             (3, 'globex', 'about', TRUE), (4, 'acme', 'about', FALSE), (5, 'globex', 'plans', TRUE), \
             (6, 'acme', 'draft', TRUE)",
        )
        .await;
        Box::pin(body).await;
    })
    .await;
}

async fn get(app: &Application, tenant: &str, path: &str) -> (u16, String) {
    let response = app
        .get(path)
        .header("x-tenant", tenant)
        .header("accept", "application/json")
        .await;
    (response.status().as_u16(), response.text())
}

/// A member's `PUT` to a form, as a Precognition request when `live`.
async fn put(app: &Application, path: &str, slug: &str, live: bool) -> (u16, String) {
    let mut request = app
        .put(path)
        .acting_as(&Member)
        .header("x-tenant", ACME)
        .header("accept", "application/json");
    if live {
        request = request.header("precognition", "true");
    }
    let response = request.json(serde_json::json!({ "slug": slug })).await;
    (response.status().as_u16(), response.text())
}

const LOADS: &str = "loads";

fn loads_app() -> Application {
    app_for(LOADS)
}

#[laravel::test(app = loads_app)]
async fn load_finds_the_tenants_row_where_the_framework_finds_any(app: Application) {
    with_notes(LOADS, async {
        // The framework's ways find Globex's note on Acme, by a key both use or only Globex does.
        assert_eq!(
            get(&app, ACME, "/framework/notes/about").await,
            (200, "3 3".into())
        );
        assert_eq!(
            get(&app, ACME, "/framework/notes/plans").await,
            (200, "5 5".into())
        );

        for (tenant, path, status, body) in [
            (ACME, "/notes/about", 200, "4"),
            (GLOBEX, "/notes/about", 200, "3"),
            (ACME, "/notes/plans", 404, ""),
            (GLOBEX, "/notes/plans", 200, "5"),
            (ACME, "/keys/4", 200, "4"),
            (ACME, "/keys/3", 404, ""),
            // By the name of another parameter.
            (ACME, "/copies/about/6", 200, "4 6"),
            (ACME, "/copies/about/5", 404, ""),
            (ACME, "/copies/plans/6", 404, ""),
        ] {
            let (found, text) = get(&app, tenant, path).await;
            assert_eq!(found, status, "{path} on {tenant}: {text}");
            assert!(status != 200 || text == body, "{path} on {tenant}: {text}");
        }

        // The row found for one tenant isn't handed to another later in the request.
        assert_eq!(
            get(&app, ACME, "/switch/about").await,
            (200, "4 3 4".into())
        );
        // Outside a tenant there's nothing to scope to.
        assert_eq!(
            get(&app, ACME, "/central/notes/about").await,
            (200, "refused".into())
        );
    })
    .await;
}

const FORMS: &str = "forms";

fn forms_app() -> Application {
    app_for(FORMS)
}

#[laravel::test(app = forms_app)]
async fn a_form_authorises_and_validates_against_the_tenants_row(app: Application) {
    with_notes(FORMS, async {
        for live in [false, true] {
            let ok = |body: &str| {
                if live {
                    (204, String::new())
                } else {
                    (200, body.to_owned())
                }
            };

            // Acme's `about` is closed. The framework asks the policy about Globex's, which is
            // open, and lets the edit of Acme's through.
            assert_eq!(put(&app, "/by-route/about", "new", live).await, ok("4 new"));
            // A policy that checks the tenant refuses it, but refuses the tenant's own open note
            // too when another tenant's row is found first.
            let policy = "/by-route-in-tenant";
            assert_eq!(
                put(&app, &format!("{policy}/about"), "new", live).await.0,
                403
            );
            assert_eq!(
                put(&app, &format!("{policy}/draft"), "new", live).await.0,
                403
            );

            // With the tenant's note, the decision is about the note being edited.
            assert_eq!(put(&app, "/loaded/about", "new", live).await.0, 403);
            assert_eq!(put(&app, "/loaded/draft", "new", live).await, ok("6 new"));

            // Its own slug is free, and the tenant's other one is taken.
            assert_eq!(
                put(&app, "/loaded/draft", "draft", live).await,
                ok("6 draft")
            );
            assert_eq!(put(&app, "/loaded/draft", "about", live).await.0, 422);
            assert_eq!(
                put(&app, "/loaded/draft", "plans", live).await,
                ok("6 plans")
            );
            // `ignore_route` skips Globex's row, so the note's own slug counts as taken.
            assert_eq!(
                put(&app, "/ignoring-route/draft", "draft", live).await.0,
                422
            );
        }

        // Without a `TenantBound` argument, the form still refuses another tenant's note.
        assert_eq!(put(&app, "/form-only/plans", "new", false).await.0, 404);
        assert_eq!(put(&app, "/form-only/draft", "new", false).await.0, 200);
    })
    .await;
}

const ORDER: &str = "order";

fn order_app() -> Application {
    app_for(ORDER)
}

/// `TenantBound<M>` before `Valid<T>` rejects another tenant's row before the form runs: this form
/// refuses everyone, so it would respond 403.
#[laravel::test(app = order_app)]
async fn tenant_bound_rejects_before_the_form_runs(app: Application) {
    with_notes(ORDER, async {
        for live in [false, true] {
            for slug in ["new", ""] {
                for note in ["3", "5", "999"] {
                    let (status, body) = put(&app, &format!("/refused/{note}"), slug, live).await;
                    assert_eq!(status, 404, "note {note}, live: {live}: {body}");
                }
                let (status, body) = put(&app, "/refused/4", slug, live).await;
                assert_eq!(status, 403, "live: {live}: {body}");
            }
        }
    })
    .await;
}
