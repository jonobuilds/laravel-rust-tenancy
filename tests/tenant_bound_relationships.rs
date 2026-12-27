//! `TenantBound<M>` scopes a nested route through the same relationship as the framework's own
//! binding. The package has a copy of the framework's rules for choosing it, so each rule is
//! compared here: with one tenant's rows in the database, `M` and `TenantBound<M>` must respond
//! alike, errors included. Then another tenant's rows, with the same slugs, must change nothing
//! for `TenantBound`.

#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::model::{BelongsTo, BelongsToMany, Changes, Draft, HasMany, Hooks, model};
use laravel::routing::Router;
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::{BelongsToTenant as _, TenantBound, TenantModel as _};
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name,
};

/// Two relationships from the child's side, each named after a route's parameter.
#[model(hooks)]
pub struct Writer {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
}
belongs_to_tenant!(Writer, tenant_id);

#[model(hooks)]
pub struct Story {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub writer_id: i64,
    pub editor_id: i64,
    #[belongs_to]
    pub writer: BelongsTo<Writer>,
    #[belongs_to]
    pub editor: BelongsTo<Writer>,
}
belongs_to_tenant!(Story, tenant_id);

/// Two relationships from the parent's side, neither named after the child: ambiguous.
#[model(hooks)]
pub struct Shelf {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many(foreign_key = "front_id")]
    pub front: HasMany<Book>,
    #[has_many(foreign_key = "back_id")]
    pub back: HasMany<Book>,
}
belongs_to_tenant!(Shelf, tenant_id);

#[model(hooks)]
pub struct Book {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub front_id: i64,
    pub back_id: i64,
}
belongs_to_tenant!(Book, tenant_id);

/// One of its two relationships has no filter, so that one owns the cards.
#[model(hooks)]
pub struct Board {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many(filter = Card::archived.eq(false))]
    pub open: HasMany<Card>,
    #[has_many]
    pub entries: HasMany<Card>,
}
belongs_to_tenant!(Board, tenant_id);

/// The relationship named after the child, in the plural, wins over one without a filter.
#[model(hooks)]
pub struct Deck {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many]
    pub everything: HasMany<Card>,
    #[has_many(filter = Card::archived.eq(false))]
    pub cards: HasMany<Card>,
    #[belongs_to_many(table = "deck_player")]
    pub players: BelongsToMany<Player>,
}
belongs_to_tenant!(Deck, tenant_id);

#[model(hooks)]
pub struct Card {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub board_id: i64,
    pub deck_id: i64,
    pub archived: bool,
}
belongs_to_tenant!(Card, tenant_id);

/// `{medium}`'s plural is irregular. Since Laravel Rust 0.6 it's `media`, so the relationship of
/// that name wins, filter and all. Before, it was `mediums`, and the one without a filter won. The
/// child's table is `media` too.
#[model(hooks)]
pub struct Album {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    #[has_many]
    pub everything: HasMany<Medium>,
    #[has_many(filter = Medium::archived.eq(false))]
    pub media: HasMany<Medium>,
}
belongs_to_tenant!(Album, tenant_id);

#[model(hooks)]
pub struct Medium {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub album_id: i64,
    pub archived: bool,
}
belongs_to_tenant!(Medium, tenant_id);

/// Related through a join table.
#[model(hooks)]
pub struct Player {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
}
belongs_to_tenant!(Player, tenant_id);

/// Not a tenant model, but the child of one and the parent of another.
#[model]
pub struct Theme {
    pub id: i64,
    pub slug: String,
    pub board_id: i64,
    #[belongs_to]
    pub board: BelongsTo<Board>,
}

/// Declared with hooks of its own.
#[model(hooks)]
pub struct Widget {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub theme_id: i64,
    #[belongs_to]
    pub theme: BelongsTo<Theme>,
}
belongs_to_tenant!(Widget, tenant_id, own_hooks);

impl Hooks for Widget {
    async fn creating(draft: &mut Draft<Self>) -> laravel::Result<()> {
        draft.set(Self::slug, "from-the-hook".to_owned());
        Self::tenant_creating(draft)
    }

    async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
        self.tenant_updating(changes)
    }

    async fn deleting(&self) -> laravel::Result<()> {
        self.tenant_deleting()
    }
}

const ACME: &str = "acme";
const GLOBEX: &str = "globex";

const TABLES: &[(&str, &str)] = &[
    ("writers", ""),
    (
        "stories",
        ", writer_id BIGINT NOT NULL, editor_id BIGINT NOT NULL",
    ),
    ("shelves", ""),
    (
        "books",
        ", front_id BIGINT NOT NULL, back_id BIGINT NOT NULL",
    ),
    ("boards", ""),
    ("decks", ""),
    (
        "cards",
        ", board_id BIGINT NOT NULL, deck_id BIGINT NOT NULL, archived BOOLEAN NOT NULL",
    ),
    ("albums", ""),
    (
        "media",
        ", album_id BIGINT NOT NULL, archived BOOLEAN NOT NULL",
    ),
    ("players", ""),
    ("widgets", ", theme_id BIGINT NOT NULL"),
];

async fn create_tables() {
    for (table, columns) in TABLES {
        execute(&format!(
            "CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL{columns})"
        ))
        .await;
    }
    execute(
        "CREATE TABLE themes (id BIGINT PRIMARY KEY, slug TEXT NOT NULL, board_id BIGINT NOT NULL)",
    )
    .await;
    execute("CREATE TABLE deck_player (deck_id BIGINT NOT NULL, player_id BIGINT NOT NULL)").await;
}

/// `tenant`'s rows, whose IDs start at `base`. The slugs are the same for every tenant.
async fn insert_rows(tenant: &str, base: i64) {
    let (one, two) = (base + 1, base + 2);
    for sql in [
        // `kim` writes `launch` and edits `recap`; `sam` the other way round.
        format!(
            "INSERT INTO writers (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'kim'), ({two}, '{tenant}', 'sam')"
        ),
        format!(
            "INSERT INTO stories (id, tenant_id, slug, writer_id, editor_id) VALUES \
             ({one}, '{tenant}', 'launch', {one}, {two}), ({two}, '{tenant}', 'recap', {two}, {one})"
        ),
        format!("INSERT INTO shelves (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'top')"),
        format!(
            "INSERT INTO books (id, tenant_id, slug, front_id, back_id) VALUES ({one}, '{tenant}', 'atlas', {one}, {one})"
        ),
        format!("INSERT INTO boards (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'main')"),
        format!("INSERT INTO decks (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'main')"),
        format!(
            "INSERT INTO cards (id, tenant_id, slug, board_id, deck_id, archived) VALUES \
             ({one}, '{tenant}', 'live', {one}, {one}, FALSE), ({two}, '{tenant}', 'old', {one}, {one}, TRUE)"
        ),
        format!("INSERT INTO albums (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'main')"),
        format!(
            "INSERT INTO media (id, tenant_id, slug, album_id, archived) VALUES \
             ({one}, '{tenant}', 'live', {one}, FALSE), ({two}, '{tenant}', 'old', {one}, TRUE)"
        ),
        format!(
            "INSERT INTO players (id, tenant_id, slug) VALUES ({one}, '{tenant}', 'ada'), ({two}, '{tenant}', 'bob')"
        ),
        format!("INSERT INTO deck_player (deck_id, player_id) VALUES ({one}, {one})"),
        format!("INSERT INTO themes (id, slug, board_id) VALUES ({one}, 'dark', {one})"),
        format!(
            "INSERT INTO widgets (id, tenant_id, slug, theme_id) VALUES ({one}, '{tenant}', 'clock', {one})"
        ),
    ] {
        execute(&sql).await;
    }
}

async fn delete_rows() {
    for (table, _) in TABLES {
        execute(&format!("DELETE FROM {table}")).await;
    }
    execute("DELETE FROM themes").await;
    execute("DELETE FROM deck_player").await;
}

/// Registers `path` twice, under `/plain` and `/bound`, binding the last model as `$child` and as
/// `TenantBound<$child>`.
macro_rules! both {
    ($route:expr, $path:literal, $child:ty) => {
        $route.get(
            concat!("/plain", $path),
            |row: $child| async move { row.slug },
        );
        $route.get(
            concat!("/bound", $path),
            |TenantBound(row): TenantBound<$child>| async move { row.slug },
        );
    };
}

fn routes(route: &mut Router) {
    let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
    route
        .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
        .group(|route| {
            both!(route, "/writers/{writer:slug}/stories/{story:slug}", Story);
            both!(route, "/editors/{editor:slug}/stories/{story:slug}", Story);
            both!(route, "/shelves/{shelf:slug}/books/{book:slug}", Book);
            both!(route, "/boards/{board:slug}/cards/{card:slug}", Card);
            both!(route, "/decks/{deck:slug}/cards/{card:slug}", Card);
            both!(route, "/albums/{album:slug}/media/{medium:slug}", Medium);
            both!(route, "/decks/{deck:slug}/players/{player:slug}", Player);
            both!(
                route,
                "/boards/{board:slug}/themes/{theme:slug}/widgets/{widget:slug}",
                Widget
            );
            both!(route, "/cards/{card:nothing}", Card);
        });
}

/// Every rule's path, with what it responds: a slug, or a part of the error's message.
const CASES: &[(&str, u16, &str)] = &[
    // The child's relationship named after the parent's parameter.
    ("/writers/kim/stories/launch", 200, "launch"),
    ("/writers/kim/stories/recap", 404, ""),
    ("/editors/kim/stories/launch", 404, ""),
    ("/editors/kim/stories/recap", 200, "recap"),
    // Two relationships and nothing to choose by.
    ("/shelves/top/books/atlas", 500, "Server Error"),
    // The parent's only relationship without a filter.
    ("/boards/main/cards/live", 200, "live"),
    ("/boards/main/cards/old", 200, "old"),
    // The parent's relationship named after the child, though it has a filter.
    ("/decks/main/cards/live", 200, "live"),
    ("/decks/main/cards/old", 404, ""),
    // The same, by an irregular plural.
    ("/albums/main/media/live", 200, "live"),
    ("/albums/main/media/old", 404, ""),
    // Through a join table.
    ("/decks/main/players/ada", 200, "ada"),
    ("/decks/main/players/bob", 404, ""),
    // A parent that isn't a tenant model, with one that is above it.
    ("/boards/main/themes/dark/widgets/clock", 200, "clock"),
    ("/boards/none/themes/dark/widgets/clock", 404, ""),
    // A field the model doesn't have.
    ("/cards/live", 500, "has no `nothing` field"),
];

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(test))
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

/// The response's status, and its body or the message of its error.
async fn get(app: &Application, tenant: &str, path: &str) -> (u16, String) {
    let response = app
        .get(path)
        .header("x-tenant", tenant)
        .header("accept", "application/json")
        .await;
    let status = response.status().as_u16();
    let body = if status == 200 {
        response.text()
    } else {
        response.json()["message"].as_str().unwrap().to_owned()
    };
    (status, body)
}

async fn assert_bound(app: &Application, tenant: &str, when: &str) {
    for (path, status, body) in CASES {
        let bound = get(app, tenant, &format!("/bound{path}")).await;
        assert_eq!(bound.0, *status, "{path} on {tenant} {when}: {}", bound.1);
        assert!(
            bound.1.contains(body),
            "{path} on {tenant} {when}: {}",
            bound.1
        );
    }
}

const RELATIONSHIPS: &str = "tb_relationships";

fn app() -> Application {
    app_for(RELATIONSHIPS)
}

#[laravel::test(app = app)]
async fn scopes_through_the_relationship_the_framework_chooses(app: Application) {
    let Some(url) = database_url(RELATIONSHIPS) else {
        return;
    };
    with_database(&url, &shared_database(RELATIONSHIPS), async {
        create_tables().await;
        insert_rows(ACME, 100).await;
        for (path, _, _) in CASES {
            assert_eq!(
                get(&app, ACME, &format!("/bound{path}")).await,
                get(&app, ACME, &format!("/plain{path}")).await,
                "{path} binds differently"
            );
        }
        assert_bound(&app, ACME, "alone").await;

        insert_rows(GLOBEX, 0).await;
        assert_bound(&app, ACME, "inserted first").await;
        assert_bound(&app, GLOBEX, "inserted second").await;

        delete_rows().await;
        insert_rows(GLOBEX, 0).await;
        insert_rows(ACME, 100).await;
        assert_bound(&app, ACME, "inserted second").await;
        assert_bound(&app, GLOBEX, "inserted first").await;
    })
    .await;
}

fn own_hooks_app() -> Application {
    app_for("tb_own_hooks")
}

#[laravel::test(app = own_hooks_app)]
async fn a_model_with_its_own_hooks_is_guarded_and_scoped(_app: Application) {
    let Some(url) = database_url("tb_own_hooks") else {
        return;
    };
    with_database(&url, &shared_database("tb_own_hooks"), async {
        create_tables().await;
        let widget = tenancy::run(&Team(ACME.into()), async {
            Widget::create().theme_id(1).slug("x").await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            (widget.tenant_id.as_str(), widget.slug.as_str()),
            (ACME, "from-the-hook")
        );
        tenancy::run(&Team(GLOBEX.into()), async {
            assert_eq!(Widget::for_tenant().unwrap().count().await.unwrap(), 0);
            // Through the hook, and past it: the write guard knows the table too.
            let error = widget.delete().await.unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&TenancyError::WrongTenant));
            let error = Widget::query().delete().await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::UncheckedTenantWrite { .. })
                ),
                "{error}"
            );
        })
        .await
        .unwrap();
    })
    .await;
}
