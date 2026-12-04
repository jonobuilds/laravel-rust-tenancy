//! Third review: the code added or changed in response to REVIEW.md and REVIEW-2.md.
//!
//! See REVIEW-3.md. Each `r3_*` test is `#[ignore]`d and asserts the safe behaviour, so it fails
//! today; its message says what happened instead. Each `sound_*` test passes and records an area
//! that was attacked and held.
//!
//! ```bash
//! export TENANCY_TEST_DATABASE_URL=postgres://tenancy_test@127.0.0.1:5432/postgres
//! cargo test --all-features --test review3                 # the sound_* tests
//! cargo test --all-features --test review3 -- --ignored    # the findings, all fail
//! ```
//!
//! Every database is named `tenancy_test_*`.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::auth::{Auth, Authenticatable, RememberToken};
use laravel::config::Env;
use laravel::db::{col, values};
use laravel::hash::{Password, PasswordHash};
use laravel::model::{self, model};
use laravel::routing::Router;
use laravel::stream::{StreamExt as _, stream};
use laravel::testing::MakesHttpRequests;
use laravel_rust_tenancy::auth::{TenantUser, TenantUsers};
use laravel_rust_tenancy::jobs::JobTenant;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::TenantModel;
use laravel_rust_tenancy::resolvers::{
    FindWith, HeaderResolver, PathResolver, SubdomainResolver, find_with, normalize_host,
};
use laravel_rust_tenancy::signed::ValidateTenantSignature;
use laravel_rust_tenancy::{
    Mode, TenancyConfig, TenancyError, Tenant, TenantKey, belongs_to_tenant, tenancy, tenant_model,
};
use support::{
    CENTRAL, PREFIX, Team, database_builder, database_builder_on, database_url, execute,
    process_key, unreachable_url, url_or_unreachable, with_database, with_database_name, with_keys,
};

/// A throwaway key for these tests only.
const TEST_APP_KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

const A: &str = "tenant_a";
const B: &str = "tenant_b";

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

fn team(key: &str) -> Team {
    Team(key.into())
}

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub slug: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

#[model(hooks)]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub tenant_id: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
}

belongs_to_tenant!(User, tenant_id);

impl TenantUser for User {
    fn user_tenant_key(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }
}

#[model]
pub struct Note {
    pub id: i64,
    pub body: String,
}

tenant_model!(Note);

fn tenancy_error(error: &laravel::Error) -> Option<&TenancyError> {
    error.downcast_ref::<TenancyError>()
}

fn is_refused<T>(result: &laravel::Result<T>) -> bool {
    matches!(
        result.as_ref().err().and_then(tenancy_error),
        Some(TenancyError::UncheckedTenantWrite { .. })
    )
}

fn outcome<T: std::fmt::Debug>(result: &laravel::Result<T>) -> String {
    match result {
        Ok(value) => format!("Ok({value:?})"),
        Err(error) => format!("Err({error})"),
    }
}

// ---------------------------------------------------------------------------------------------
// Single-database mode
// ---------------------------------------------------------------------------------------------

fn shared_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r3_{test}")))
}

fn single_app_for(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database(test)),
        |config| {
            config.mode = Mode::SingleDatabase;
        },
    )
    .create()
}

/// Posts 1 (tenant A, `A secret`) and 2 (tenant B, `B public`), both slug `hello`.
async fn with_posts<Fut: Future<Output = ()>>(test: &'static str, body: Fut) {
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &shared_database(test), async {
        execute(
            "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
             slug TEXT NOT NULL, title TEXT NOT NULL)",
        )
        .await;
        execute(
            "INSERT INTO posts (tenant_id, slug, title) VALUES \
             ('tenant_a', 'hello', 'A secret'), ('tenant_b', 'hello', 'B public')",
        )
        .await;
        Box::pin(body).await;
    })
    .await;
}

/// Every post as `id:tenant:slug:title`, read with no tenant filter.
async fn posts() -> Vec<String> {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "SELECT id, tenant_id, slug, title FROM posts ORDER BY id",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{}:{}:{}:{}",
                row.try_get::<i64>("id").unwrap(),
                row.try_get::<String>("tenant_id").unwrap(),
                row.try_get::<String>("slug").unwrap(),
                row.try_get::<String>("title").unwrap()
            )
        })
        .collect()
}

const SEEDED: [&str; 2] = ["1:tenant_a:hello:A secret", "2:tenant_b:hello:B public"];

/// Run raw `sql` as tenant B.
async fn raw_as_b(sql: &'static str) -> laravel::Result<()> {
    Box::pin(tenancy::run(&team(B), async {
        laravel::db::default_connection()?
            .query(support::q(sql))
            .statement()
            .await
            .map(|_| ())
    }))
    .await
    .unwrap()
}

// R3-1: a write token left behind by `TenantUsers`.

async fn users() -> Vec<String> {
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "SELECT id, tenant_id, email FROM users ORDER BY id",
        ))
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            format!(
                "{}:{}:{}",
                row.try_get::<i64>("id").unwrap(),
                row.try_get::<String>("tenant_id").unwrap(),
                row.try_get::<String>("email").unwrap()
            )
        })
        .collect()
}

/// An unscoped builder update of tenant A's user: the kind of write the allowlist exists to
/// refuse inside tenant B's scope.
async fn bare_update_of_tenant_a() -> String {
    let result = laravel::db::table("users")
        .filter(col("id").eq(1))
        .update(values! { email: "taken-over@b.test" })
        .await;
    if is_refused(&result) {
        "refused".into()
    } else {
        outcome(&result)
    }
}

fn token_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &shared_database("token")),
        |config| {
            config.mode = Mode::SingleDatabase;
        },
    )
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_auth(|auth, _config| {
        auth.session::<TenantUsers<model::Users<User>>>();
    })
    .with_routing(|routing, _config| {
        routing.web(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(|route| {
                    route.get("/login", |auth: Auth<User>| async move {
                        let user = User::for_tenant()?.first().await?.expect("a seeded user");
                        auth.login(&user).await?;
                        Ok::<_, laravel::Error>("logged in")
                    });
                    // The control: the same write with no password change before it.
                    route.get("/bare", || async { bare_update_of_tenant_a().await });
                    // A password change, as a profile form does, then the same write.
                    route.get("/change", |auth: Auth<User>| async move {
                        auth.update_password(&Password::from("a new password".to_owned()))
                            .await?;
                        Ok::<_, laravel::Error>(bare_update_of_tenant_a().await)
                    });
                });
        });
    })
    .create()
}

/// R3-1. `TenantUsers::update_password` vouches for one update, and the framework's `save` then
/// runs the model's `updating` hook, which vouches for the same update again. One token is
/// consumed; the other stays in the scope and lets the next `UPDATE` on `users` through
/// unchecked.
#[laravel::test(app = token_app)]
async fn r3_1_a_password_change_leaves_no_write_token_behind(app: Application) {
    let Some(url) = database_url("r3_1") else {
        return;
    };
    with_database(&url, &shared_database("token"), async {
        execute(
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
             email TEXT NOT NULL, password TEXT NOT NULL, remember_token TEXT)",
        )
        .await;
        let hash = laravel::hash::make("secret").await.unwrap();
        for (id, tenant, email) in [(1_i64, A, "a@a.test"), (2, B, "b@b.test")] {
            laravel::db::default_connection()
                .unwrap()
                .query(support::q(
                    "INSERT INTO users (id, tenant_id, email, password) VALUES ($1, $2, $3, $4)",
                ))
                .bind(id)
                .bind(tenant)
                .bind(email)
                .bind(hash.0.clone())
                .statement()
                .await
                .unwrap();
        }

        let login = app.get("/login").header("x-tenant", B).await;
        login.assert_status(200);

        // The control holds today: the allowlist refuses the unscoped update.
        let bare = app
            .get("/bare")
            .header("x-tenant", B)
            .with_cookies_from(&login)
            .await;
        assert_eq!(bare.text(), "refused", "the control write wasn't refused");

        let changed = app
            .get("/change")
            .header("x-tenant", B)
            .with_cookies_from(&login)
            .await;
        // Safe: still refused. Today: `Ok(1)`, and tenant A's user has B's email.
        assert_eq!(
            changed.text(),
            "refused",
            "after a password change in tenant B, an unscoped update of tenant A's user \
             passed the write guard; users: {:?}",
            users().await
        );
        assert_eq!(
            users().await,
            ["1:tenant_a:a@a.test", "2:tenant_b:b@b.test"]
        );
    })
    .await;
}

// R3-2: the hooks vouch for a row they never looked at.

fn forged_app() -> Application {
    single_app_for("forged")
}

/// R3-2. The `deleting` hook compares the *instance's* tenant column with the scope and leaves a
/// token; the statement is `DELETE … WHERE id = $1`. The key is a public field: an instance of the current
/// tenant's whose `id` is reassigned to another tenant's row is vouched for, and deletes that
/// row.
#[laravel::test(app = forged_app)]
#[ignore = "R3-2: known limit of experimental single-database mode; the planned row-level security closes it on PostgreSQL, and no database-enforced fix is planned on MySQL or SQLite"]
async fn r3_2_a_model_with_a_reassigned_key_cannot_delete_another_tenants_row(_app: Application) {
    with_posts("forged", async {
        // Tenant B's own row, pointed at tenant A's id, as `post.id = input.id` would.
        let mut forged = Post::find(2).await.unwrap().unwrap();
        forged.id = 1;
        let result = Box::pin(tenancy::run(&team(B), forged.delete()))
            .await
            .unwrap();

        // Safe: nothing of tenant A's is deleted (an error, or zero rows). Today: `Ok(1)`.
        assert_eq!(
            posts().await,
            SEEDED,
            "tenant B deleted tenant A's post through a model delete, which returned {}",
            outcome(&result)
        );
    })
    .await;
}

fn forged_update_app() -> Application {
    single_app_for("forgedup")
}

/// R3-2, the update half: the same forged instance overwrites tenant A's row.
#[laravel::test(app = forged_update_app)]
#[ignore = "R3-2: known limit of experimental single-database mode; the planned row-level security closes it on PostgreSQL, and no database-enforced fix is planned on MySQL or SQLite"]
async fn r3_2_a_model_with_a_reassigned_key_cannot_update_another_tenants_row(_app: Application) {
    with_posts("forgedup", async {
        let mut forged = Post::find(2).await.unwrap().unwrap();
        forged.id = 1;
        let result = Box::pin(tenancy::run(&team(B), async {
            forged.update().title("Defaced by B").await
        }))
        .await
        .unwrap();

        // Safe: tenant A's row is untouched. Today: its title is `Defaced by B`.
        assert_eq!(
            posts().await,
            SEEDED,
            "tenant B overwrote tenant A's post through a model update, which returned {}",
            outcome(&result)
        );
    })
    .await;
}

// R3-3: raw SQL the allowlist lets through.

fn only_app() -> Application {
    single_app_for("only")
}

/// R3-3a. `referenced_tables` doesn't read the table after `ONLY` in an update or delete, so the
/// guard decides the statement touches no tenant table at all.
#[laravel::test(app = only_app)]
async fn r3_3_the_write_guard_reads_only_in_updates_and_deletes(_app: Application) {
    with_posts("only", async {
        let moved =
            raw_as_b("UPDATE ONLY posts SET tenant_id = 'tenant_b', title = 'taken' WHERE id = 1")
                .await;
        let deleted = raw_as_b("DELETE FROM ONLY posts WHERE tenant_id = 'tenant_a'").await;

        // Safe: both refused. Today: both `Ok`, and tenant A's post now belongs to B.
        assert!(
            is_refused(&moved) && is_refused(&deleted),
            "`UPDATE ONLY` returned {} and `DELETE FROM ONLY` returned {}; rows: {:?}",
            outcome(&moved),
            outcome(&deleted),
            posts().await
        );
    })
    .await;
}

fn comment_app() -> Application {
    single_app_for("comment")
}

/// R3-3b. `is_scoped` doesn't know SQL comments, so a tenant predicate inside one counts as a
/// top-level conjunct.
#[laravel::test(app = comment_app)]
async fn r3_3_a_predicate_inside_a_comment_does_not_scope_a_delete(_app: Application) {
    with_posts("comment", async {
        let result =
            raw_as_b("DELETE FROM posts WHERE true /* and posts.tenant_id = 'tenant_b' and */")
                .await;

        // Safe: refused. Today: `Ok`, and every tenant's posts are gone.
        assert!(
            is_refused(&result),
            "a delete whose only tenant predicate is in a comment returned {}; rows: {:?}",
            outcome(&result),
            posts().await
        );
    })
    .await;
}

fn row_app() -> Application {
    single_app_for("row")
}

/// R3-3c. `assigns_column` reads `SET a = …, b = …` only. A row assignment sets the tenant column
/// without being seen, so tenant B can write a row into tenant A.
#[laravel::test(app = row_app)]
async fn r3_3_a_row_assignment_cannot_set_the_tenant_column(_app: Application) {
    with_posts("row", async {
        let result = raw_as_b(
            "UPDATE posts SET (title, tenant_id) = ('planted by B', 'tenant_a') \
             WHERE posts.tenant_id = 'tenant_b'",
        )
        .await;

        // Safe: refused, as `SET tenant_id = …` is. Today: `Ok`, and B's post is now A's.
        assert!(
            is_refused(&result),
            "an update that sets the tenant column by row assignment returned {}; rows: {:?}",
            outcome(&result),
            posts().await
        );
    })
    .await;
}

// Sound: the builder's own writes, and awkward keys in the inlined literal.

fn awkward_app() -> Application {
    single_app_for("awkward")
}

/// Keys that are valid under `[a-z0-9_-]{1,64}` but look like SQL: each tenant's scoped mass
/// update and delete touch only its own rows, and the guard recognises its literal.
#[laravel::test(app = awkward_app)]
async fn sound_awkward_keys_scope_their_own_rows_only(_app: Application) {
    with_posts("awkward", async {
        let long = "a".repeat(64);
        let keys = [
            "or", "and", "null", "-", "--", "-1", "0", "select", "x--y", &long,
        ];
        for key in keys {
            Box::pin(tenancy::run(&team(key), async {
                Post::create()
                    .slug("mine")
                    .title("before")
                    .await
                    .unwrap_or_else(|error| panic!("creating as {key}: {error}"));
            }))
            .await
            .unwrap();
        }
        for key in keys {
            let updated = Box::pin(tenancy::run(&team(key), async {
                Post::for_tenant()?.update().title("after").await
            }))
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("updating as {key}: {error}"));
            assert_eq!(updated, 1, "tenant {key} updated {updated} rows");
        }
        let deleted = Box::pin(tenancy::run(&team("or"), async {
            Post::for_tenant()?.delete().await
        }))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(deleted, 1);

        let rows = posts().await;
        assert_eq!(rows.len(), 2 + keys.len() - 1, "{rows:?}");
        assert!(rows.contains(&SEEDED[0].to_owned()) && rows.contains(&SEEDED[1].to_owned()));
        assert!(!rows.iter().any(|row| row.contains(":or:")), "{rows:?}");

        // A builder made for one tenant doesn't pass the guard in another tenant's scope.
        let for_a = Box::pin(tenancy::run(&team(A), async { Post::for_tenant() }))
            .await
            .unwrap()
            .unwrap();
        let crossed = Box::pin(tenancy::run(&team(B), async {
            for_a.update().title("crossed").await
        }))
        .await
        .unwrap();
        assert!(is_refused(&crossed), "{}", outcome(&crossed));
    })
    .await;
}

// ---------------------------------------------------------------------------------------------
// Database per tenant
// ---------------------------------------------------------------------------------------------

fn central_database(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r3c_{test}")))
}

fn central_app_for(test: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central_database(test)),
        |_config| {},
    )
    .create()
}

/// Run `body` with a central `notes` table (`central secret`) and one tenant whose `notes`
/// table says `tenant note`.
async fn with_notes<F, Fut>(test: &'static str, body: F)
where
    F: FnOnce(Team) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(url) = database_url(test) else {
        return;
    };
    with_database(&url, &central_database(test), async {
        // Through an unregistered connection, which the central-connection rule doesn't watch.
        let manager = laravel::db::manager();
        let setup = manager
            .connect(manager.configuration(CENTRAL).unwrap())
            .unwrap();
        for sql in [
            "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
            "INSERT INTO notes VALUES (1, 'central secret')",
        ] {
            setup.query(support::q(sql)).statement().await.unwrap();
        }
        setup.close().await;

        let key = format!("r3{test}{}", std::process::id());
        with_keys(&url, vec![key], |teams| async move {
            let team = teams[0].clone();
            Box::pin(tenancy::run(&team, async {
                execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)").await;
                execute("INSERT INTO notes VALUES (1, 'tenant note')").await;
            }))
            .await
            .unwrap();
            Box::pin(body(team)).await;
        })
        .await;
    })
    .await;
}

/// What raw `sql` on the central connection gives tenant code: the value, or the rule's refusal.
async fn central_read(team: &Team, sql: &'static str) -> String {
    let result = Box::pin(tenancy::run(team, async {
        laravel::db::connection(CENTRAL)?
            .query(support::q(sql))
            .scalar::<String>()
            .await
    }))
    .await
    .unwrap();
    match result {
        Ok(value) => format!("read {value:?}"),
        Err(error) => match tenancy_error(&error) {
            Some(TenancyError::TenantTableOnCentral { .. }) => "TenantTableOnCentral".into(),
            _ => format!("other error: {error}"),
        },
    }
}

fn rule_app() -> Application {
    central_app_for("rule")
}

/// R3-4. Rule A refuses a declared tenant table on the central connection inside a tenant scope,
/// but only finds a table directly after `from`, `join`, `into`, `update` or `table`. A table
/// later in a comma list, after `ONLY`, or with no space before it isn't seen.
#[laravel::test(app = rule_app)]
async fn r3_4_the_central_rule_sees_every_way_to_name_a_table(_app: Application) {
    with_notes("rule", |team| async move {
        // The plain form is refused today.
        assert_eq!(
            central_read(&team, "SELECT body FROM notes").await,
            "TenantTableOnCentral"
        );

        let mut missed = Vec::new();
        for sql in [
            "SELECT body FROM (SELECT 1) AS one, notes",
            "SELECT body FROM ONLY notes",
            "SELECT body FROM\"notes\"",
            "SELECT body FROM notes*",
        ] {
            let seen = central_read(&team, sql).await;
            if seen != "TenantTableOnCentral" {
                missed.push(format!("{sql} => {seen}"));
            }
        }
        // Safe: every form is refused. Today: each reads `central secret`.
        assert!(
            missed.is_empty(),
            "tenant code read the central `notes` table: {missed:#?}"
        );
    })
    .await;
}

fn held_app() -> Application {
    central_app_for("held")
}

/// R3-5. `for_tenant()` checks the scope when it's called and returns an ordinary builder, which
/// picks its connection when it runs. Awaited after the scope has ended (a stream body, a task,
/// a value returned out of `tenancy::run`), it reads the central table. Rule A doesn't apply
/// there, because no tenant scope is active.
#[laravel::test(app = held_app)]
async fn r3_5_a_for_tenant_query_never_reads_the_central_database(_app: Application) {
    with_notes("held", |team| async move {
        let query = Box::pin(tenancy::run(&team, async { Note::for_tenant() }))
            .await
            .unwrap()
            .unwrap();
        let read = match query.get().await {
            Ok(notes) => notes
                .into_iter()
                .map(|note| note.body)
                .collect::<Vec<_>>()
                .join(","),
            Err(error) => format!("error: {error}"),
        };

        // Safe: the tenant's row, or an error. Today: `central secret`.
        assert!(
            read == "tenant note" || read.starts_with("error"),
            "a for_tenant() query awaited after its scope read {read:?}"
        );
    })
    .await;
}

// Sound: scopes, streams and the registry, on an application that never connects.

fn offline_app() -> Application {
    database_builder(&unreachable_url(), |config| {
        config.central_domains = vec!["example.test".into()];
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(|route| {
                    route.get("/header", || async { tenancy::require_key() });
                });
            route
                .middleware(InitializeTenancy::new(PathResolver, teams()))
                .group(|route| {
                    route.get("/{tenant}/path", || async { tenancy::require_key() });
                });
            route
                .middleware(InitializeTenancy::new(SubdomainResolver::new(), teams()))
                .group(|route| {
                    route.get("/host", || async { tenancy::require_key() });
                });
        });
    })
    .create()
}

/// The checked key and the connection queries would use, as one comparable string.
fn where_am_i() -> String {
    let key = match tenancy::checked_key() {
        Ok(key) => format!("{key:?}"),
        Err(error) => match tenancy_error(&error) {
            Some(TenancyError::ScopeConnectionMismatch { .. }) => "ScopeConnectionMismatch".into(),
            Some(TenancyError::TenantConnectionWithoutTenant { .. }) => {
                "TenantConnectionWithoutTenant".into()
            }
            _ => format!("other error: {error}"),
        },
    };
    format!(
        "{key} on {}",
        laravel::db::manager().default_connection_name()
    )
}

/// Nested `run` and `central`, and every way the key and the connection can disagree.
#[laravel::test(app = offline_app)]
async fn sound_nested_scopes_and_mismatches_fail_closed(_app: Application) {
    let (acme, globex) = (team("acme"), team("globex"));

    tenancy::run(&acme, async {
        assert_eq!(where_am_i(), "Some(\"acme\") on tenant_acme");
        tenancy::central(async {
            assert_eq!(where_am_i(), "None on central");
            tenancy::run(&globex, async {
                assert_eq!(where_am_i(), "Some(\"globex\") on tenant_globex");
            })
            .await
            .unwrap();
            assert_eq!(where_am_i(), "None on central");
        })
        .await;
        assert_eq!(where_am_i(), "Some(\"acme\") on tenant_acme");

        // The framework resets the connection, the scope remains: refused.
        laravel::db::using_connection(CENTRAL, async {
            assert_eq!(where_am_i(), "ScopeConnectionMismatch on central");
            assert!(tenancy::require_key().is_err());
            assert!(Note::for_tenant().is_err());
            assert!(JobTenant::current().is_err());
            // `central` inside the mismatch is central, and the mismatch is back afterwards.
            tenancy::central(async { assert_eq!(where_am_i(), "None on central") }).await;
            assert_eq!(where_am_i(), "ScopeConnectionMismatch on central");
        })
        .await;

        // Another tenant's connection under this tenant's key: refused.
        tenancy::run(&globex, async {}).await.unwrap();
        laravel::db::using_connection("tenant_globex", async {
            assert_eq!(where_am_i(), "ScopeConnectionMismatch on tenant_globex");
            // `central` with a tenant's connection forced under it: refused too.
        })
        .await;
        tenancy::central(laravel::db::using_connection("tenant_globex", async {
            assert_eq!(
                where_am_i(),
                "TenantConnectionWithoutTenant on tenant_globex"
            );
            assert!(JobTenant::current().is_err());
        }))
        .await;
    })
    .await
    .unwrap();

    // A tenant's connection with no scope at all.
    laravel::db::using_connection("tenant_acme", async {
        assert_eq!(where_am_i(), "TenantConnectionWithoutTenant on tenant_acme");
    })
    .await;
    assert_eq!(where_am_i(), "None on central");
}

/// A `tenancy::stream` runs as the tenant it was made in wherever it's polled, and leaves
/// nothing behind when it's dropped half-way.
#[laravel::test(app = offline_app)]
async fn sound_a_tenant_stream_keeps_its_scope_wherever_it_is_polled(_app: Application) {
    let (acme, globex) = (team("acme"), team("globex"));
    let make = || {
        tenancy::stream(stream! {
            loop {
                yield where_am_i();
            }
        })
    };
    let mut body = Box::pin(tenancy::run(&acme, async { make() }).await.unwrap());
    let expected = Some("Some(\"acme\") on tenant_acme".to_owned());

    // After the scope ended, as the server polls a response body.
    assert_eq!(body.next().await, expected);
    assert_eq!(where_am_i(), "None on central");
    // Inside another tenant's scope, and inside `central`.
    let in_globex = tenancy::run(&globex, async {
        let item = body.next().await;
        (item, where_am_i())
    })
    .await
    .unwrap();
    assert_eq!(
        in_globex,
        (expected.clone(), "Some(\"globex\") on tenant_globex".into())
    );
    assert_eq!(tenancy::central(body.next()).await, expected);
    // On a task that never had the scope.
    let mut body = tokio::spawn(async move {
        let item = body.next().await;
        assert_eq!(tenancy::current_key(), None);
        (item, body)
    })
    .await
    .unwrap();
    assert_eq!(body.0, expected);

    // Cancelled mid-stream: the polling task is left with no tenant.
    drop(body.1.next());
    drop(body);
    assert_eq!(where_am_i(), "None on central");

    // A stream made centrally inside a tenant scope stays central.
    let mut central = Box::pin(
        tenancy::run(&acme, tenancy::central(async { make() }))
            .await
            .unwrap(),
    );
    assert_eq!(
        tenancy::run(&globex, central.next()).await.unwrap(),
        Some("None on central".to_owned())
    );
}

#[derive(Clone)]
struct Shared(&'static str);

impl Tenant for Shared {
    fn tenant_key(&self) -> String {
        self.0.into()
    }

    fn connection_name(&self) -> String {
        "tenant_shared".into()
    }
}

/// Two tenants that claim one connection name: the second is refused, at any time, including
/// when both register at once.
#[laravel::test(app = offline_app)]
async fn sound_one_connection_name_never_serves_two_tenants(_app: Application) {
    let conflict = |result: laravel::Result<()>| {
        matches!(
            result.as_ref().err().and_then(tenancy_error),
            Some(TenancyError::ConnectionNameConflict { .. })
        )
    };

    let (first, second) = tokio::join!(
        tenancy::run(&Shared("one"), tokio::task::yield_now()),
        tenancy::run(&Shared("two"), tokio::task::yield_now()),
    );
    assert!(
        first.is_ok() != second.is_ok(),
        "exactly one of two concurrent registrations may win"
    );
    let (winner, loser) = if first.is_ok() {
        ("one", "two")
    } else {
        ("two", "one")
    };
    assert!(conflict(if first.is_ok() { second } else { first }));

    // Long after the winner's scope ended, and repeatedly.
    for _ in 0..3 {
        assert!(conflict(tenancy::run(&Shared(loser), async {}).await));
        tenancy::run(&Shared(winner), async {
            assert_eq!(
                laravel::db::manager().default_connection_name(),
                "tenant_shared"
            );
        })
        .await
        .unwrap();
    }
}

/// Uppercase keys are rejected, never folded, at every entry point that takes a key. A host is
/// the exception by design: DNS names are case-insensitive, so `ACME.example.test` is `acme`.
#[laravel::test(app = offline_app)]
async fn sound_uppercase_keys_are_rejected_at_every_entry_point(app: Application) {
    app.get("/header")
        .header("x-tenant", "acme")
        .await
        .assert_status(200)
        .assert_see("acme");
    for key in ["Acme", "ACME", "acmE"] {
        app.get("/header")
            .header("x-tenant", key)
            .await
            .assert_status(404);
    }
    app.get("/acme/path").await.assert_status(200);
    app.get("/Acme/path").await.assert_status(404);
    app.get("/%41cme/path").await.assert_status(404);

    let host = app.get("http://ACME.Example.Test/host").await;
    host.assert_status(200);
    assert_eq!(host.text(), "acme");

    // Job payloads.
    assert!(serde_json::from_str::<JobTenant>("\"acme\"").is_ok());
    assert!(serde_json::from_str::<JobTenant>("\"Acme\"").is_err());
    // A tenant value that reports an uppercase key can't be entered.
    assert!(tenancy::run(&team("Acme"), async {}).await.is_err());
    assert!(TenantKey::parse("Acme").is_err());

    // Database names: a 64-byte key is refused, not truncated into another tenant's name.
    let config = laravel::config();
    let tenancy_config = config.section::<TenancyConfig>();
    assert!(
        tenancy_config
            .database_name(&TenantKey::parse("a".repeat(64)).unwrap())
            .is_err()
    );
}

/// Host tricks: none makes a central host look like a tenant's, or one tenant's host another's.
#[test]
fn sound_host_normalisation_resolves_no_host_to_the_wrong_tenant() {
    let central = ["example.com".to_owned()];
    let resolver = SubdomainResolver::new();
    let key = |host: &str| resolver.key_for_host(host, &central);
    let mut config = TenancyConfig::default();
    config.central_domains = central.to_vec();

    for host in [
        "acme.example.com",
        "ACME.EXAMPLE.COM.",
        "acme.example.com:8080",
        "acme.example.com.:443",
        "acme.example.com:",
    ] {
        assert_eq!(key(host).as_deref(), Some("acme"), "{host}");
    }
    for host in [
        "example.com",
        "example.com.",
        "acme.example.com..",
        "acme..example.com",
        ".example.com",
        "a.acme.example.com",
        "acme.example.com.evil.test",
        "acme.example.comx",
        "acmeexample.com",
        "acme.example.com:evil",
        "[::1]",
        "[::1]:8080",
        "[acme.example.com]:80",
        "",
    ] {
        assert_eq!(key(host), None, "{host}");
    }
    // Userinfo and other junk can end up in the label, but never as a valid key.
    for host in [
        "evil@acme.example.com",
        "acme:pw@x.example.com",
        "acme%2e.example.com",
    ] {
        assert!(
            key(host).is_none_or(|key| !TenantKey::is_valid(&key)),
            "{host}"
        );
    }
    // A punycode label is a key of its own, not the tenant it looks like.
    assert_eq!(
        key("xn--cme-2na.example.com").as_deref(),
        Some("xn--cme-2na")
    );

    for host in [
        "example.com",
        "EXAMPLE.com.",
        "example.com:443",
        "example.com.:80",
    ] {
        assert!(config.is_central_domain(host), "{host}");
    }
    for host in [
        "example.com..",
        "acme.example.com",
        "example.com@evil.test",
        "[::1]",
    ] {
        assert!(!config.is_central_domain(host), "{host}");
    }
    assert_eq!(normalize_host("[::1]:8080"), "[::1]");
    assert_eq!(normalize_host("[::1"), "[::1");
}

// Sound: signed URLs.

async fn download() -> laravel::Result<String> {
    Ok(format!("download for {}", tenancy::require_key()?))
}

fn signed_app() -> Application {
    database_builder(&unreachable_url(), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .replace_env(Env::from_iter([
        ("APP_ENV", "testing"),
        ("APP_KEY", TEST_APP_KEY),
    ]))
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(|route| {
                    route.get("/link", || async {
                        laravel_rust_tenancy::signed::signed_route(download, [("page", "2")])
                    });
                    route.get("/expired-link", || async {
                        laravel_rust_tenancy::signed::temporary_signed_route(
                            download,
                            laravel::time::Timestamp::UNIX_EPOCH,
                            Vec::<(&str, &str)>::new(),
                        )
                    });
                    route.get("/reserved-link", || async {
                        laravel_rust_tenancy::signed::signed_route(
                            download,
                            [("_tenant", "globex")],
                        )
                    });
                    route.middleware(ValidateTenantSignature).group(|route| {
                        route.get("/download", download);
                    });
                });
        });
    })
    .create()
}

/// A signature made for one tenant can't be moved to another by adding, repeating, reordering
/// or re-encoding `_tenant`, and an expired link stays expired.
#[laravel::test(app = signed_app)]
async fn sound_a_tenant_signed_url_cannot_be_moved_to_another_tenant(app: Application) {
    let link = app.get("/link").header("x-tenant", "acme").await;
    link.assert_status(200);
    let url = link.text();
    let path = url[url.find("/download").expect("a download URL")..].to_owned();
    assert!(path.contains("_tenant=acme"), "{path}");

    app.get(&path)
        .header("x-tenant", "acme")
        .await
        .assert_status(200)
        .assert_see("download for acme");

    let (base, query) = path.split_once('?').unwrap();
    let signature = query
        .split('&')
        .find(|pair| pair.starts_with("signature="))
        .unwrap();
    let unsigned: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.starts_with("signature="))
        .collect();
    let attempts = [
        // Unchanged, as another tenant.
        path.clone(),
        // A second `_tenant`, in every position.
        format!("{path}&_tenant=globex"),
        format!("{base}?_tenant=globex&{query}"),
        format!("{base}?{}&{signature}&_tenant=globex", unsigned.join("&")),
        // Edited, and encoded so that only a decoder sees the name.
        path.replace("_tenant=acme", "_tenant=globex"),
        path.replace("_tenant=acme", "%5Ftenant=globex"),
        format!("{path}&%5Ftenant=globex"),
        path.replace("_tenant=acme", "_tenant=acme&_tenant=globex"),
        path.replace("_tenant=acme", "_tenant[]=globex"),
        // Dropped.
        path.replace("_tenant=acme", "x=1"),
    ];
    for attempt in &attempts {
        let response = app.get(attempt).header("x-tenant", "globex").await;
        assert!(
            !response.text().contains("download for globex"),
            "{attempt} opened globex's download"
        );
        response.assert_status(403);
    }
    // The doubled forms don't work for the signing tenant either.
    app.get(&attempts[1])
        .header("x-tenant", "acme")
        .await
        .assert_status(403);

    let expired = app.get("/expired-link").header("x-tenant", "acme").await;
    expired.assert_status(200);
    let expired = expired.text();
    let expired = &expired[expired.find("/download").expect("a download URL")..];
    app.get(expired)
        .header("x-tenant", "acme")
        .await
        .assert_status(403);

    // The helper refuses a caller-supplied `_tenant`.
    app.get("/reserved-link")
        .header("x-tenant", "acme")
        .await
        .assert_status(500);
}

// Sound: keys that are awkward in a database or connection name.

fn names_app() -> Application {
    database_builder(&url_or_unreachable(), |_config| {}).create()
}

/// A leading hyphen, digits only and a reserved word each get their own database, and each
/// scope reaches exactly that database.
#[laravel::test(app = names_app)]
async fn sound_awkward_keys_reach_their_own_database(_app: Application) {
    let Some(url) = database_url("sound_awkward_keys_reach_their_own_database") else {
        return;
    };
    let pid = std::process::id();
    let keys = vec![
        format!("-r3-{pid}"),
        format!("{pid}"),
        format!("select-{pid}"),
    ];
    with_keys(&url, keys, |teams| async move {
        for team in &teams {
            let database = Box::pin(tenancy::run(team, async {
                support::scalar("SELECT current_database()::text").await
            }))
            .await
            .unwrap();
            assert_eq!(database, format!("{PREFIX}{}", team.0));
        }
    })
    .await;
}
