//! Laravel's AI SDK inside a tenant: agent streams, stored conversations, attachments, generated
//! media, the embeddings cache and broadcasting.
//!
//! In both modes, on the driver `TENANCY_TEST_DRIVER` selects. The model is Laravel's own fake, so
//! nothing calls a provider.

#![cfg(feature = "ai")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use laravel::Application;
use laravel::ai::{self, Agent, AnonymousAgent, Event, Message, Reply, Tools};
use laravel::http::{IntoResponse, client};
use laravel::lang;
use laravel::model::model;
use laravel::routing::Params;
use laravel::testing::{MakesConsoleRequests as _, MakesHttpRequests as _};
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{HeaderResolver, find_with};
use laravel_rust_tenancy::{
    Mode, TenantKey, Tenants, ai as tenant_ai, belongs_to_tenant, tenancy, tenant_migration,
};
use serde_json::json;
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, driver, unique_key,
    with_database, with_database_name,
};

/// The SDK's conversation tables, as a tenant migration file has them, on every driver.
mod conversations {
    laravel::ai::tables!();
}

#[model(hooks, table = "notes")]
struct Note {
    id: i64,
    tenant_id: String,
    body: String,
}

belongs_to_tenant!(Note, tenant_id);

async fn create_notes(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("notes", |table| {
            table.id();
            table.string("tenant_id");
            table.string("body");
        })
        .await
}

/// What ran, and the tenant it ran as: `{tag}/{what}/{tenant or error}`.
static SEEN: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn saw(tag: &str, what: &str) {
    let tenant = tenancy::require_key().unwrap_or_else(|_| "no tenant".into());
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(format!("{tag}/{what}/{tenant}"));
}

/// What `tag`'s run recorded, without the tag.
fn seen(tag: &str) -> Vec<String> {
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|line| line.strip_prefix(&format!("{tag}/")).map(str::to_owned))
        .collect()
}

/// An agent whose every part records the tenant it runs as.
struct Clerk {
    tag: String,
}

/// Who the tenant is, and what it's called in the database the tool reads.
#[ai::tool]
async fn whoami(agent: &Clerk) -> laravel::Result<String> {
    saw(&agent.tag, "whoami");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let notes = Note::for_tenant()?.pluck(Note::body).await?;
    Ok(format!(
        "{} in {} has {}",
        tenancy::require_key()?,
        lang::locale(),
        notes.join("+")
    ))
}

/// Write a note for the tenant.
#[ai::tool]
async fn remember(agent: &Clerk, body: String) -> laravel::Result<String> {
    saw(&agent.tag, "remember");
    let note = Note::create()
        .tenant_id(tenancy::require_key()?)
        .body(body)
        .await?;
    Ok(note.body)
}

/// Write a note, then change it: two statements, with a query between.
#[ai::tool]
async fn revise(body: String) -> laravel::Result<String> {
    let mut note = Note::create()
        .tenant_id(tenancy::require_key()?)
        .body("draft".to_owned())
        .await?;
    Note::for_tenant()?.count().await?;
    note.update().body(body).await?;
    Ok(note.body)
}

/// Count the tenant's notes, a few times.
#[ai::tool]
async fn count() -> laravel::Result<String> {
    for _ in 0..5 {
        Note::for_tenant()?.count().await?;
    }
    Ok("counted".into())
}

/// Starts, and takes longer than anyone waits.
#[ai::tool]
async fn dawdle(agent: &Clerk) -> laravel::Result<String> {
    saw(&agent.tag, "dawdle");
    tokio::time::sleep(Duration::from_millis(300)).await;
    saw(&agent.tag, "dawdled");
    Ok("slowly".into())
}

/// Starts a task without the tenant's help, which goes on after the stream has ended.
#[ai::tool]
async fn leave_a_task(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    let (started, start) = tokio::sync::oneshot::channel();
    laravel::task::spawn(async move {
        saw(&tag, "early");
        let _ = started.send(());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let refused = tenancy::checked_key().is_err();
        saw(&tag, if refused { "late refused" } else { "late" });
    });
    let _ = start.await;
    Ok("started".into())
}

/// The log label.
#[ai::tool]
async fn label(agent: &Clerk) -> laravel::Result<String> {
    let label = laravel::context::get::<String>("tenant");
    saw(&agent.tag, &format!("label {label:?}"));
    Ok("labelled".into())
}

/// Works as another tenant and centrally, then as its own again.
#[ai::tool]
async fn wander(agent: &Clerk, other: String) -> laravel::Result<String> {
    let inside = tenancy::run(&Team(other), async { tenancy::current_key() }).await?;
    let central = tenancy::central(async { tenancy::current_key() }).await;
    let spawned = tenancy::spawn(async { tenancy::current_key() }).await?;
    saw(&agent.tag, "wander");
    Ok(format!("{inside:?} {central:?} {spawned:?}"))
}

#[ai::agent]
impl Agent for Clerk {
    fn instructions(&self) -> String {
        saw(&self.tag, "instructions");
        "Keep the tenant's notes.".into()
    }

    async fn messages(&self) -> laravel::Result<Vec<Message>> {
        saw(&self.tag, "messages");
        Ok(Vec::new())
    }

    fn tools(&self) -> Tools<Self> {
        saw(&self.tag, "tools");
        ai::tools![
            whoami,
            remember,
            revise,
            count,
            wander,
            dawdle,
            leave_a_task,
            label
        ]
    }
}

const OWNER: (&str, i64) = ("users", 1);

async fn chat(
    Params((format, tag)): Params<(String, String)>,
) -> laravel::Result<impl IntoResponse> {
    lang::set_locale("fr");
    let finished = tag.clone();
    let stream = tenant_ai::stream(
        Clerk { tag }
            .for_user(tenant_ai::participant(OWNER)?)
            .prompt("What do you know?"),
    )
    .on_finish(move |response| async move {
        saw(&finished, &format!("finished {}", response.output));
        Ok(())
    });
    Ok(match format.as_str() {
        "vercel" => stream.vercel(),
        "ag-ui" => stream.ag_ui(),
        _ => stream,
    })
}

/// The framework's own stream, unwrapped.
async fn plain(Params(tag): Params<String>) -> impl IntoResponse {
    let finished = tag.clone();
    Clerk { tag }
        .prompt("What do you know?")
        .stream()
        .on_finish(move |_| async move {
            saw(&finished, "finished");
            Ok(())
        })
}

/// An application whose central database is `central`.
fn app(url: &str, central: &str, mode: Mode) -> Application {
    database_builder_on(url, &with_database_name(url, central), move |config| {
        config.mode = mode;
        config.central_domains = vec!["example.test".into()];
    })
    .with_config(|config, _| {
        let mut ai = laravel::config::ai::Ai::default();
        ai.add_provider(
            "openai",
            laravel::config::ai::OpenAi::with_api_key("test").base_url("https://ai.test/v1"),
        );
        config.set(ai);
        config
            .cache
            .add_store("shared", laravel::config::cache::StoreConfig::Memory);
    })
    .with_services(|app| {
        let teams = || find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
        app.instance(Tenants::new(teams()));
        app.instance(
            TenantMigrations::new()
                .add(
                    "0001_conversations",
                    tenant_migration!(conversations::migrate),
                )
                .add("0002_notes", tenant_migration!(create_notes)),
        );
    })
    .with_routing(|routing, _config| {
        routing.routes(|route| {
            let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams))
                .group(|route| {
                    route.get("/chat/{format}/{tag}", chat);
                    route.get("/plain/{tag}", plain);
                });
        });
    })
    .create()
}

/// Two tenants, each with one note of its own (`note of {key}`), in `mode`.
async fn with_two_tenants(
    test: &'static str,
    mode: Mode,
    body: impl AsyncFnOnce(&Application, &Team, &Team),
) {
    let Some(url) = database_url(test) else {
        return;
    };
    let central = format!("{PREFIX}{}", unique_key("ai"));
    let app = app(&url, &central, mode);
    let running = app.clone();
    app.scope(async move || {
        with_database(&url, &central, async {
            let keys = [unique_key("aia"), unique_key("aib")];
            let body = async |teams: Vec<Team>| {
                for team in &teams {
                    if mode == Mode::Database {
                        running
                            .command(&format!("tenants:migrate --tenant={}", team.0))
                            .await
                            .assert_successful();
                    }
                    as_tenant(team, async {
                        Note::create()
                            .tenant_id(team.0.clone())
                            .body(format!("note of {}", team.0))
                            .await
                            .unwrap();
                    })
                    .await;
                }
                body(&running, &teams[0], &teams[1]).await;
            };
            if mode == Mode::Database {
                support::with_keys(&url, keys.to_vec(), |teams| Box::pin(body(teams))).await;
            } else {
                laravel::db::connection(CENTRAL)
                    .unwrap()
                    .transaction(async |tx| {
                        conversations::migrate(tx).await?;
                        create_notes(tx).await
                    })
                    .await
                    .unwrap();
                Box::pin(body(keys.map(Team).to_vec())).await;
            }
        })
        .await;
    })
    .await;
}

async fn as_tenant<F: Future>(team: &Team, work: F) -> F::Output {
    Box::pin(tenancy::run(team, work)).await.unwrap()
}

/// Each test in both modes.
macro_rules! in_both_modes {
    ($($(#[$doc:meta])* $name:ident($app:ident, $a:ident, $b:ident) $body:block)*) => {
        mod database_per_tenant {
            use super::*;
            $($(#[$doc])* #[tokio::test] async fn $name() {
                with_two_tenants(concat!("db_", stringify!($name)), Mode::Database, async |$app, $a, $b| $body).await;
            })*
        }
        mod single_database {
            use super::*;
            $($(#[$doc])* #[tokio::test] async fn $name() {
                with_two_tenants(concat!("one_", stringify!($name)), Mode::SingleDatabase, async |$app, $a, $b| $body).await;
            })*
        }
    };
}

/// Every key the parts of a run saw.
fn tenants_seen(tag: &str) -> Vec<String> {
    let mut keys: Vec<String> = seen(tag)
        .iter()
        .map(|line| line.rsplit('/').next().unwrap().to_owned())
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Wait until `done`, as a dropped stream's task ends a moment later.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// The stored conversations' IDs and participant types, on the current connection.
async fn stored() -> Vec<(String, String)> {
    laravel::db::table("agent_conversations")
        .select(["id", "participant_type"])
        .order_by(laravel::db::col("id"))
        .get::<(String, String)>()
        .await
        .unwrap()
}

async fn messages_of(conversation: &str) -> i64 {
    let count = laravel::db::table("agent_conversation_messages")
        .filter(laravel::db::col("conversation_id").eq(conversation))
        .count()
        .await
        .unwrap();
    i64::try_from(count).unwrap()
}

/// Start a conversation as the current tenant, for `owner`, and return its ID.
async fn converse(owner: (String, String), said: &str) -> String {
    let _fake = ai::fake().reply::<AnonymousAgent>("noted");
    ai::agent("Take notes.")
        .for_user(owner)
        .prompt(said)
        .await
        .unwrap()
        .conversation_id
        .expect("a stored conversation")
        .as_str()
        .to_owned()
}

/// Whether the current tenant can go on with `conversation` as `owner`, and what the model is
/// shown of it.
async fn resume(owner: (String, String), conversation: &str) -> Result<String, u16> {
    let fake = ai::fake().reply::<AnonymousAgent>("noted");
    let resumed = ai::agent("Take notes.")
        .conversation(Some(conversation), owner)
        .prompt("Go on")
        .await;
    match resumed {
        Ok(_) => Ok(format!("{:?}", fake.recorded()[0].messages)),
        Err(error) => Err(error.status().as_u16()),
    }
}

fn plain_owner() -> (String, String) {
    (OWNER.0.to_owned(), OWNER.1.to_string())
}

/// Make a conversation look unused for a year.
async fn age(conversation: &str) {
    let changed = laravel::db::table("agent_conversations")
        .filter(laravel::db::col("id").eq(conversation))
        .update(laravel::db::values! {
            updated_at: laravel::now().checked_sub(365.days()).unwrap().timestamp(),
        })
        .await
        .unwrap();
    assert_eq!(changed, 1);
}

in_both_modes! {
    /// The model's steps, the tools and `on_finish` all run after the handler has returned, as
    /// the tenant whose request it was, in the language the handler chose. The response is each
    /// protocol's own.
    a_streamed_response_keeps_the_tenant(app, a, b) {
        for (format, marker) in [
            ("laravel", "event: stream_end"),
            ("vercel", "data: [DONE]"),
            ("ag-ui", "RUN_FINISHED"),
        ] {
            for team in [a, b] {
                let tag = unique_key(format);
                let _fake = Clerk::fake().script([
                    Reply::calls(vec![
                        ("whoami".into(), json!({})),
                        ("wander".into(), json!({ "other": b.0 })),
                    ]),
                    Reply::text("done"),
                ]);
                let response = app
                    .get(format!("http://example.test/chat/{format}/{tag}"))
                    .header("x-tenant", &team.0)
                    .await;
                response.assert_ok();
                let body = response.text();
                assert!(body.contains(marker), "{format}: {body}");
                let expected = format!("{} in fr has note of {}", team.0, team.0);
                assert!(body.contains(&expected), "{format}: no `{expected}` in {body}");
                assert_eq!(tenants_seen(&tag), [team.0.as_str()], "{:?}", seen(&tag));
                assert!(
                    seen(&tag).contains(&format!("finished done/{}", team.0)),
                    "{:?}",
                    seen(&tag)
                );
                assert_eq!(tenant_ai::__streaming(&team.0), 0, "a finished stream is held");
            }
        }
        // The conversations the streams stored are each tenant's own.
        for team in [a, b] {
            let mine = as_tenant(team, async {
                let owner = tenant_ai::participant(OWNER).unwrap();
                stored().await.into_iter().filter(|(_, kind)| *kind == owner.0).count()
            }).await;
            assert_eq!(mine, 3);
        }
    }

    /// The framework's own stream runs with no tenant. In database mode it's refused, as it kept
    /// the tenant's connection. In single-database mode only code that asks for the tenant is.
    known_limit_a_plain_stream_has_no_tenant(app, a, _b) {
        let tag = unique_key("plain");
        let _fake = Clerk::fake().reply("done");
        app.get(format!("http://example.test/plain/{tag}"))
            .header("x-tenant", &a.0)
            .await
            .assert_ok()
            .text();
        assert_eq!(tenants_seen(&tag), ["no tenant"], "{:?}", seen(&tag));
        assert!(seen(&tag).contains(&"messages/no tenant".to_owned()));
    }

    /// `.broadcast()` sends each event to the tenant's own channel, with the tools in the tenant.
    /// The prompt's own `.broadcast()` starts a plain stream, so its tools have no tenant even
    /// here, inside the scope.
    a_broadcast_stream_keeps_the_tenant(_app, a, _b) {
        let fake = laravel::broadcast::fake();
        let script = || [Reply::call("whoami", json!({})), Reply::text("done")];
        let (tag, plain) = (unique_key("cast"), unique_key("plaincast"));
        as_tenant(a, async {
            let scripted = Clerk::fake().script(script());
            let channel = laravel_rust_tenancy::broadcast::private("calls.42").unwrap();
            tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go"))
                .broadcast(channel.clone())
                .await
                .unwrap();
            drop(scripted);
            let _fake = Clerk::fake().script(script());
            let _ = Clerk { tag: plain.clone() }.prompt("Go").broadcast(channel).await;
        })
        .await;
        assert_eq!(tenants_seen(&tag), [a.0.as_str()]);
        let results = fake.broadcast_named("tool_result");
        assert_eq!(results[0].channels, [format!("private-tenant.{}.calls.42", a.0)]);
        assert!(results[0].payload.to_string().contains(&format!("has note of {}", a.0)));
        // Pinned: use `ai::stream(prompt).broadcast(channel)`.
        assert_eq!(tenants_seen(&plain), ["no tenant"]);
    }

    /// Streams of two tenants, started in one request's context and read at once, each after its
    /// own scope has ended.
    streams_read_at_once_after_their_scopes_stay_apart(_app, a, b) {
        let _fake = Clerk::fake().script([
            Reply::call("whoami", json!({})),
            Reply::text("done"),
        ]).script([
            Reply::call("whoami", json!({})),
            Reply::text("done"),
        ]);
        let mut streams = Vec::new();
        for (team, language) in [(a, "es"), (b, "de")] {
            streams.push(as_tenant(team, async {
                lang::set_locale(language);
                tenant_ai::stream(Clerk { tag: team.0.clone() }.prompt("Go"))
            }).await);
        }
        assert_eq!(tenancy::current_key(), None);
        let replies = futures_util::future::join_all(streams.into_iter().map(|mut stream| async move {
            let mut said = String::new();
            while let Some(event) = stream.next().await {
                if let Event::ToolResult { result, .. } = event.unwrap() {
                    said = result.output.as_text().clone();
                }
            }
            said
        }))
        .await;
        assert_eq!(replies, [
            format!("{} in es has note of {}", a.0, a.0),
            format!("{} in de has note of {}", b.0, b.0),
        ]);
        assert_eq!(tenants_seen(&a.0), [a.0.as_str()]);
        assert_eq!(tenants_seen(&b.0), [b.0.as_str()]);
    }

    /// The scope the stream was started in, whatever it is: central work inside a tenant stays
    /// central, and with no scope at all the wrapper changes nothing.
    a_stream_keeps_a_central_scope(_app, a, _b) {
        let (inside, outside) = (unique_key("central"), unique_key("none"));
        let _fake = Clerk::fake().reply("done").reply("done");
        let stream = as_tenant(a, async {
            tenancy::central(async {
                tenant_ai::stream(Clerk { tag: inside.clone() }.prompt("Go"))
            }).await
        }).await;
        assert_eq!(stream.finish().await.unwrap().output, "done");
        tenant_ai::stream(Clerk { tag: outside.clone() }.prompt("Go")).finish().await.unwrap();
        assert_eq!(tenants_seen(&inside), ["no tenant"]);
        assert_eq!(tenants_seen(&outside), ["no tenant"]);
    }

    /// A client that disconnects stops the tools. `on_abort` runs as the tenant, and the scope is
    /// let go.
    a_dropped_stream_aborts_as_the_tenant(_app, a, _b) {
        let tag = unique_key("abort");
        let _fake = Clerk::fake().script([
            Reply::call("dawdle", json!({})),
            Reply::text("done"),
        ]);
        let aborted = tag.clone();
        let mut stream = as_tenant(a, async {
            tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go"))
                .on_abort(move || saw(&aborted, "aborted"))
        })
        .await;
        stream.next().await.unwrap().unwrap();
        eventually("the tool starts", || seen(&tag).contains(&format!("dawdle/{}", a.0))).await;
        assert_eq!(tenant_ai::__streaming(&a.0), 1);
        drop(stream);
        assert!(seen(&tag).contains(&format!("aborted/{}", a.0)), "{:?}", seen(&tag));
        eventually("the scope is let go", || tenant_ai::__streaming(&a.0) == 0).await;
        assert!(!seen(&tag).iter().any(|line| line.starts_with("dawdled")), "{:?}", seen(&tag));
    }

    /// `laravel::task::spawn` in a tool has the tenant while the stream runs. After that it's
    /// refused, never taken for central code.
    a_task_that_outlives_its_stream_is_refused(_app, a, _b) {
        let tag = unique_key("outlive");
        let _fake = Clerk::fake().script([
            Reply::call("leave_a_task", json!({})),
            Reply::text("done"),
        ]);
        let stream = as_tenant(a, async {
            tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go"))
        })
        .await;
        stream.finish().await.unwrap();
        eventually("the task ends", || seen(&tag).iter().any(|line| line.starts_with("late"))).await;
        let late: Vec<String> = seen(&tag)
            .into_iter()
            .filter(|line| line.starts_with("early") || line.starts_with("late"))
            .collect();
        assert_eq!(late, [format!("early/{}", a.0), "late refused/no tenant".to_owned()]);
    }

    /// The log label names the tenant while its stream runs, and no longer.
    the_log_label_lasts_as_long_as_the_stream(_app, a, _b) {
        let label = || laravel::context::get::<String>("tenant");
        let tag = unique_key("label");
        let _fake = Clerk::fake().script([
            Reply::call("label", json!({})),
            Reply::text("done"),
        ]);
        let stream = as_tenant(a, async {
            tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go"))
        })
        .await;
        stream.finish().await.unwrap();
        assert!(seen(&tag).contains(&format!("label Some({:?})/{}", a.0, a.0)), "{:?}", seen(&tag));
        assert_eq!(label(), None);
    }

    /// Tools the model calls at once run at once, in one task. In single-database mode the write
    /// guard allows one statement at a time per task, and other tools' statements come between.
    tools_that_write_at_once_all_write(_app, a, _b) {
        let tag = unique_key("writes");
        let _fake = Clerk::fake().script([
            Reply::calls((0..12).map(|n| match n % 3 {
                0 => ("remember".into(), json!({ "body": format!("fact {n:02}") })),
                1 => ("count".into(), json!({})),
                _ => ("revise".into(), json!({ "body": format!("fact {n:02}") })),
            }).collect()),
            Reply::text("done"),
        ]);
        let mut written = as_tenant(a, async {
            let mut stream = tenant_ai::stream(Clerk { tag }.prompt("Go"));
            let mut results = Vec::new();
            while let Some(event) = stream.next().await {
                if let Event::ToolResult { result, .. } = event.unwrap() {
                    results.push(result.output.as_text().clone());
                }
            }
            results
        })
        .await;
        written.sort();
        let mut expected: Vec<String> =
            (0..12).filter(|n| n % 3 != 1).map(|n| format!("fact {n:02}")).collect();
        expected.extend((0..4).map(|_| "counted".to_owned()));
        expected.sort();
        assert_eq!(written, expected);
    }

    /// With [`tenant_ai::participant`], user 1 of one tenant can't go on with the conversation of
    /// user 1 of another.
    a_conversation_is_only_its_own_tenants(_app, a, b) {
        let theirs = as_tenant(a, async {
            converse(tenant_ai::participant(OWNER).unwrap(), "the secret of a").await
        }).await;
        let shown = as_tenant(a, async {
            resume(tenant_ai::participant(OWNER).unwrap(), &theirs).await
        }).await;
        assert!(shown.unwrap().contains("the secret of a"));
        let refused = as_tenant(b, async {
            resume(tenant_ai::participant(OWNER).unwrap(), &theirs).await
        }).await;
        assert_eq!(refused, Err(404));
        // Nor can another user of the same tenant.
        let refused = as_tenant(a, async {
            resume(tenant_ai::participant(("users", 2)).unwrap(), &theirs).await
        }).await;
        assert_eq!(refused, Err(404));
        assert!(tenant_ai::participant(OWNER).is_err(), "no tenant, no participant");
    }

    /// Pruning as one tenant leaves another's old conversations, and its own recent ones.
    pruning_deletes_only_the_tenants_own(_app, a, b) {
        let mut kept = Vec::new();
        let mut pruned = Vec::new();
        for team in [a, b] {
            as_tenant(team, async {
                let owner = || tenant_ai::participant(OWNER).unwrap();
                let (old, recent) = (converse(owner(), "old").await, converse(owner(), "new").await);
                age(&old).await;
                if team.0 == a.0 { pruned.push(old) } else { kept.push((b, old)) }
                kept.push((team, recent));
            }).await;
        }
        let deleted = as_tenant(a, async {
            tenant_ai::prune_conversations(30.days()).await.unwrap()
        }).await;
        assert_eq!(deleted, 1);
        for (team, id) in kept {
            as_tenant(team, async {
                assert!(stored().await.iter().any(|(stored, _)| *stored == id));
                assert_eq!(messages_of(&id).await, 2);
            }).await;
        }
        as_tenant(a, async {
            assert!(!stored().await.iter().any(|(stored, _)| *stored == pruned[0]));
            assert_eq!(messages_of(&pruned[0]).await, 0);
            assert_eq!(tenant_ai::prune_conversations(30.days()).await.unwrap(), 0);
        }).await;
        assert!(tenant_ai::prune_conversations(30.days()).await.is_err());
    }

    /// The SDK reads and writes files at the path it's given. With the package's
    /// `storage::path`, that's the tenant's own.
    files_are_the_tenants_with_its_storage_path(_app, a, b) {
        let _disk = laravel::storage::fake("local");
        let _images = ai::fake_images();
        for team in [a, b] {
            let (stored, plain) = as_tenant(team, async {
                let image = ai::image("A logo").await.unwrap();
                let folder = laravel_rust_tenancy::storage::path("generated").unwrap();
                (image.store(folder).await.unwrap(), image.store("generated").await.unwrap())
            }).await;
            assert!(stored.starts_with(&format!("tenants/{}/generated/", team.0)), "{stored}");
            // Pinned: a plain path has no tenant in it.
            assert!(plain.starts_with("generated/"), "{plain}");

            as_tenant(team, async {
                let brief = laravel_rust_tenancy::storage::path("brief.txt").unwrap();
                laravel::storage::put(&brief, format!("brief of {}", team.0)).await.unwrap();
            }).await;
        }
        for team in [a, b] {
            let sent = as_tenant(team, async {
                let http = client::fake().with("*", client::response().status(500));
                let brief = laravel_rust_tenancy::storage::path("brief.txt").unwrap();
                let _ = ai::prompt("Read this")
                    .provider("openai")
                    .attach(ai::Attachment::from_storage(brief))
                    .await;
                let recorded = http.recorded();
                String::from_utf8_lossy(recorded[0].0.body()).into_owned()
            }).await;
            let brief = format!("brief of {}", team.0);
            assert!(sent.contains(&brief) || sent.contains(&base64(&brief)), "{sent}");
        }
    }

    /// A conversation keeps a reference to a file attached from a disk, and reads the file again on
    /// each later turn. The reference is the path it was given, so with `storage::path` it stays
    /// the tenant's: neither tenant is ever shown the other's file, and a deleted one is a note.
    a_conversations_files_are_read_again_from_the_tenants_storage(_app, a, b) {
        let _disk = laravel::storage::fake("local");
        let mut conversations = Vec::new();
        for team in [a, b] {
            conversations.push((team, as_tenant(team, async {
                write_brief(&format!("first brief of {}", team.0)).await;
                let brief = laravel_rust_tenancy::storage::path("brief.txt").unwrap();
                let (sent, conversation) = turn(None, Some(brief)).await;
                assert!(shows(&sent, &format!("first brief of {}", team.0)), "{sent}");
                conversation
            }).await));
        }
        for (team, _) in &conversations {
            as_tenant(team, write_brief(&format!("other brief of {}", team.0))).await;
        }
        for (team, conversation) in &conversations {
            let other = if team.0 == a.0 { b } else { a };
            as_tenant(team, async {
                let (sent, _) = turn(Some(conversation), None).await;
                assert!(shows(&sent, &format!("other brief of {}", team.0)), "{sent}");
                for tried in ["first", "other"] {
                    assert!(!shows(&sent, &format!("{tried} brief of {}", other.0)), "{sent}");
                }
                // Streamed, after the handler has returned.
                let sent = streamed_turn(conversation).await;
                assert!(shows(&sent, &format!("other brief of {}", team.0)), "{sent}");
                // Deleted with the tenant's files.
                laravel_rust_tenancy::storage::disk("local").unwrap().delete_all().await.unwrap();
                let (sent, _) = turn(Some(conversation), None).await;
                assert!(sent.contains("`brief.txt` is no longer available"), "{sent}");
            }).await;
        }
    }

    /// Cached embeddings are the tenant's when they're cached in a tenant store, as the default
    /// store is. In a store of the framework's own every tenant shares them.
    cached_embeddings_are_kept_apart_by_a_tenant_store(_app, a, b) {
        let http = client::fake().with("*", client::response().json(json!({
            "object": "list",
            "model": "text-embedding-3-small",
            "data": [{ "object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3] }],
            "usage": { "prompt_tokens": 1, "total_tokens": 1 },
        })));
        let mut cached = Vec::new();
        for store in ["tenant", "shared"] {
            for team in [a, a, b] {
                cached.push(as_tenant(team, async {
                    ai::embed("the same text")
                        .provider("openai")
                        .dimensions(3)
                        .cache()
                        .cache_store(store)
                        .await
                        .unwrap()
                        .cached
                }).await);
            }
        }
        assert_eq!(cached, [false, true, false, false, true, true]);
        assert_eq!(http.recorded().len(), 3);
    }
}

/// Write the current tenant's `brief.txt`.
async fn write_brief(text: &str) {
    let disk = laravel_rust_tenancy::storage::disk("local").unwrap();
    disk.put("brief.txt", text.to_owned()).await.unwrap();
}

/// Whether `sent`, a request to the provider, has a file with this text in it.
fn shows(sent: &str, text: &str) -> bool {
    sent.contains(text) || sent.contains(&base64(text))
}

/// A turn of a stored conversation with a real provider, with `file` attached from the default
/// disk. Returns what the provider was sent, and the conversation's ID.
async fn turn(conversation: Option<&str>, file: Option<String>) -> (String, String) {
    let http = client::fake().with(
        "*",
        client::response().json(json!({
            "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "noted" }] }],
        })),
    );
    let owner = tenant_ai::participant(OWNER).unwrap();
    let mut prompt = ai::agent("Take notes.")
        .conversation(conversation, owner)
        .prompt("Read this")
        .provider("openai");
    if let Some(file) = file {
        prompt = prompt.attach(ai::Attachment::from_storage(file));
    }
    let reply = prompt.await.unwrap();
    let sent = String::from_utf8_lossy(http.recorded()[0].0.body()).into_owned();
    let conversation = reply.conversation_id.expect("a stored conversation");
    (sent, conversation.as_str().to_owned())
}

/// The next turn of `conversation`, as an [`ai::stream`](tenant_ai::stream).
async fn streamed_turn(conversation: &str) -> String {
    let http = client::fake().with("*", client::response().status(500));
    let owner = tenant_ai::participant(OWNER).unwrap();
    let prompt = ai::agent("Take notes.")
        .conversation(Some(conversation), owner)
        .prompt("Go on")
        .provider("openai");
    let mut events = tenant_ai::stream(prompt);
    while events.next().await.is_some() {}
    String::from_utf8_lossy(http.recorded()[0].0.body()).into_owned()
}

fn base64(text: &str) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    text.as_bytes()
        .chunks(3)
        .flat_map(|chunk| {
            let bits = (0..3).fold(0_u32, |bits, n| {
                bits << 8 | u32::from(chunk.get(n).copied().unwrap_or(0))
            });
            (0..4).map(move |n| {
                if n > chunk.len() {
                    '='
                } else {
                    char::from(LETTERS[(bits >> (18 - 6 * n)) as usize & 63])
                }
            })
        })
        .collect()
}

/// What [`tenant_ai::participant`] prevents. In single-database mode the conversation tables have
/// no tenant column, so a participant that two tenants both have is one participant: tenant B's
/// user 1 is shown what tenant A's said. And the framework's pruning deletes every tenant's.
#[tokio::test]
async fn known_limit_plain_participants_are_shared_in_single_database_mode() {
    with_two_tenants(
        "one_plain_participants",
        Mode::SingleDatabase,
        async |_app, a, b| {
            let theirs = as_tenant(a, async {
                converse(plain_owner(), "the secret of a").await
            })
            .await;
            let shown = as_tenant(b, async { resume(plain_owner(), &theirs).await }).await;
            assert!(shown.unwrap().contains("the secret of a"));

            age(&theirs).await;
            let deleted = as_tenant(b, async {
                assert_eq!(tenant_ai::prune_conversations(30.days()).await.unwrap(), 0);
                ai::prune_conversations(30.days()).await.unwrap()
            })
            .await;
            assert_eq!(deleted, 1);
        },
    )
    .await;
}

/// The documentation's `UPDATE`, for an application that stored conversations with plain
/// participants before: afterwards each is its tenant's, and one of no known user is untouched.
#[tokio::test]
async fn the_documented_update_gives_stored_conversations_their_tenant() {
    let page = include_str!("../docs/features/ai.md");
    // The page's first statement is for PostgreSQL and SQLite, its second for MySQL.
    let statement = if driver() == TestDriver::MySql { 2 } else { 1 };
    let update = page.split("```sql\n").nth(statement).unwrap();
    let update = update.split("```").next().unwrap();
    with_two_tenants("one_update", Mode::SingleDatabase, async |_app, a, b| {
        support::execute("CREATE TABLE users (id BIGINT PRIMARY KEY, tenant_id VARCHAR(64))").await;
        for (id, team) in [(1, a), (2, b)] {
            support::execute(&format!("INSERT INTO users VALUES ({id}, '{}')", team.0)).await;
        }
        let mut theirs = Vec::new();
        for (id, team) in [(1, a), (2, b), (3, a)] {
            theirs.push(
                as_tenant(team, async {
                    converse(("users".to_owned(), id.to_string()), "from before").await
                })
                .await,
            );
        }
        support::execute(update.trim().trim_end_matches(';')).await;
        for (id, team, other, conversation) in [(1, a, b, &theirs[0]), (2, b, a, &theirs[1])] {
            let resumed = async |team: &Team| {
                as_tenant(team, async {
                    let owner = tenant_ai::participant(("users", id)).unwrap();
                    resume(owner, conversation).await
                })
                .await
            };
            assert!(resumed(team).await.unwrap().contains("from before"));
            assert_eq!(resumed(other).await, Err(404));
        }
        let unknown = stored().await.into_iter().find(|(id, _)| *id == theirs[2]);
        assert_eq!(unknown.unwrap().1, "users");
    })
    .await;
}

/// More conversations than one page of pruning, among others whose participant type is only like
/// the tenant's: `_` in a key is a wildcard in `LIKE`, which ignores case too.
#[tokio::test]
async fn pruning_goes_through_every_page_and_matches_the_tenant_exactly() {
    with_two_tenants("one_pages", Mode::SingleDatabase, async |_app, a, _b| {
        let mine = format!("tenant:{}:users", a.0);
        let decoys = [
            format!("tenant:{}:users", a.0.replace('_', "x")),
            mine.to_uppercase(),
            format!("tenant:{}2:users", a.0),
            "users".to_owned(),
        ];
        let kinds: Vec<&String> = decoys
            .iter()
            .chain(std::iter::repeat_n(&mine, 1101))
            .collect();
        for (page, kinds) in kinds.chunks(200).enumerate() {
            let mut values = Vec::new();
            for (n, kind) in kinds.iter().enumerate() {
                values.push(format!(
                    "('{page:03}-{n:03}', '{kind}', '1', 't', '2020-01-01 00:00:00', \
                     '2020-01-01 00:00:00')"
                ));
            }
            let values = values.join(", ");
            support::execute(&format!(
                "INSERT INTO agent_conversations \
                 (id, participant_type, participant_id, title, created_at, updated_at) \
                 VALUES {values}"
            ))
            .await;
        }
        let deleted = as_tenant(a, async {
            tenant_ai::prune_conversations(30.days()).await.unwrap()
        })
        .await;
        assert_eq!(deleted, 1101);
        let mut left: Vec<String> = stored().await.into_iter().map(|(_, kind)| kind).collect();
        let mut expected = decoys.to_vec();
        left.sort();
        expected.sort();
        assert_eq!(left, expected);
    })
    .await;
}

/// A tenant's database copied for another tenant, as a template or a staging copy, still names the
/// first one's files in its conversations. The next turn there sends the first tenant's file to
/// the model.
#[tokio::test]
async fn known_limit_a_copied_conversation_reads_the_originals_files() {
    with_two_tenants("copied_files", Mode::Database, async |_app, a, b| {
        let _disk = laravel::storage::fake("local");
        let (conversation, rows, messages) = as_tenant(a, async {
            write_brief("a's own brief").await;
            let brief = laravel_rust_tenancy::storage::path("brief.txt").unwrap();
            let (_, conversation) = turn(None, Some(brief)).await;
            let rows: Vec<(String, String, String)> = laravel::db::table("agent_conversations")
                .select(["participant_type", "participant_id", "title"])
                .get()
                .await
                .unwrap();
            let messages: Vec<(String, String, String, String, String)> =
                laravel::db::table("agent_conversation_messages")
                    .select(["agent", "role", "status", "content", "payload"])
                    .order_by("id")
                    .get()
                    .await
                    .unwrap();
            (conversation, rows, messages)
        })
        .await;
        as_tenant(b, async {
            write_brief("b's own brief").await;
            let now = laravel::now().timestamp();
            // As the copy holds it.
            for (kind, id, title) in rows {
                laravel::db::table("agent_conversations")
                    .insert(laravel::db::values! {
                        id: conversation.as_str(), participant_type: kind, participant_id: id,
                        title: title, created_at: now, updated_at: now
                    })
                    .await
                    .unwrap();
            }
            for (agent, role, status, content, payload) in messages {
                laravel::db::table("agent_conversation_messages")
                    .insert(laravel::db::values! {
                        conversation_id: conversation.as_str(), agent: agent, role: role,
                        status: status, content: content, payload: payload, created_at: now
                    })
                    .await
                    .unwrap();
            }
            let (sent, _) = turn(Some(&conversation), None).await;
            assert!(shows(&sent, "a's own brief"), "{sent}");
        })
        .await;
    })
    .await;
}
