//! Review 10: what runs as the wrong tenant, or as none, inside `ai::stream`.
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

use laravel::Application;
use laravel::ai::{self, Agent, AnonymousAgent, Message, Reply, Tools};
use laravel::model::model;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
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

/// The SDK's conversation tables, as a tenant migration file has them.
mod conversations {
    laravel::ai::tables!();
}

/// The same tables with shorter index names. `ai::tables!()` names two indexes with more than the
/// 64 characters MySQL allows, so there the migration is written out, as the documentation shows.
mod conversations_on_mysql {
    pub async fn migrate(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
        tx.schema()
            .create("agent_conversations", |table| {
                table.string("id").length(36).primary();
                table.string("participant_type");
                table.string("participant_id");
                table.string("title");
                table.long_text("meta").nullable();
                table.timestamp("created_at");
                table.timestamp("updated_at");

                table
                    .index(["participant_type", "participant_id", "updated_at"])
                    .name("agent_conversations_participant_index");
                table.index(["updated_at"]);
            })
            .await?;
        tx.schema()
            .create("agent_conversation_messages", |table| {
                table.id();
                table.string("conversation_id").length(36);
                table.string("agent");
                table.string("role").length(32);
                table.string("status").length(32);
                table.long_text("content");
                table.long_text("payload");
                table.long_text("usage").nullable();
                table.long_text("meta").nullable();
                table.timestamp("created_at");

                table.index(["conversation_id", "id"]);
                table
                    .index(["conversation_id", "status", "created_at"])
                    .name("agent_conversation_messages_status_index");
            })
            .await
    }
}

async fn create_conversations(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    if driver() == TestDriver::MySql {
        conversations_on_mysql::migrate(tx).await
    } else {
        conversations::migrate(tx).await
    }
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

/// What ran, and what it saw: `{tag}/{what}`.
static SEEN: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);

fn saw(tag: &str, what: &str) {
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(format!("{tag}/{what}"));
}

fn seen(tag: &str) -> Vec<String> {
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|line| line.strip_prefix(&format!("{tag}/")).map(str::to_owned))
        .collect()
}

/// The error's name, without the parts that differ between runs.
fn name_of(error: &laravel::Error) -> String {
    let text = error
        .downcast_ref::<laravel_rust_tenancy::TenancyError>()
        .map_or_else(|| error.to_string(), |error| format!("{error:?}"));
    text.split([' ', '{', '(']).next().unwrap().to_owned()
}

/// What code that forgot to scope itself can do here: whose tenant it is, how many notes a plain
/// query reads, and whether an unscoped mass update is let through.
async fn probe(tag: &str) {
    let key = tenancy::current_key().unwrap_or_else(|| "none".into());
    let read = match Note::query().count().await {
        Ok(count) => format!("{count}"),
        Err(error) => name_of(&error),
    };
    let wrote = match Note::query()
        .update()
        .body(format!("defaced by {tag}"))
        .await
    {
        Ok(count) => format!("{count}"),
        Err(error) => name_of(&error),
    };
    saw(tag, &format!("key={key} read={read} wrote={wrote}"));
}

/// A plain job, with no `TenantAware`, as an application has many of.
#[derive(laravel::queue::Queueable)]
struct Tidy {
    tag: String,
}

#[laravel::queue::job(name = "review10.tidy")]
impl Tidy {
    async fn handle(self) -> laravel::Result<()> {
        probe(&self.tag).await;
        Ok(())
    }
}

fn teams() -> impl laravel_rust_tenancy::resolvers::TenantFinder<Tenant = Team> {
    find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) })
}

/// The same job with its tenant, as the documentation asks for.
#[derive(laravel::queue::Queueable)]
struct TidyAsTenant {
    tag: String,
    tenant: JobTenant,
}

#[laravel::queue::job(name = "review10.tidy_as_tenant")]
impl TidyAsTenant {
    fn middleware(&self) -> TenantAware<impl laravel_rust_tenancy::resolvers::TenantFinder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        probe(&self.tag).await;
        Ok(())
    }
}

#[derive(laravel::event::Event, laravel::queue::Queueable)]
pub struct Filed {
    pub tag: String,
}

#[laravel::event::listener(queued)]
async fn on_filed(event: laravel::event::Event<Filed>) -> laravel::Result<()> {
    probe(&event.tag).await;
    Ok(())
}

struct Clerk {
    tag: String,
}

/// Dispatch a job that runs now.
#[ai::tool]
async fn tidy(agent: &Clerk) -> laravel::Result<String> {
    laravel::queue::dispatch_sync(Tidy {
        tag: agent.tag.clone(),
    })
    .await?;
    Ok("tidied".into())
}

/// Dispatch an event with a queued listener.
#[ai::tool]
async fn file(agent: &Clerk) -> laravel::Result<String> {
    laravel::event::dispatch(Filed {
        tag: agent.tag.clone(),
    })
    .await?;
    Ok("filed".into())
}

/// Leave a task that goes on after the stream has ended.
#[ai::tool]
async fn linger(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    laravel::task::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        probe(&tag).await;
    });
    Ok("left".into())
}

/// Work for another tenant: a plain task, and a callback after a commit.
#[ai::tool]
async fn visit(agent: &Clerk, other: String) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    tenancy::run(&Team(other), async {
        let spawned = tag.clone();
        laravel::task::spawn(async move {
            saw(
                &spawned,
                &format!("spawned key={:?}", tenancy::current_key()),
            );
            let made = async {
                Note::create()
                    .tenant_id(tenancy::require_key()?)
                    .body("for the other tenant, from a task".to_owned())
                    .await
            }
            .await;
            saw(
                &spawned,
                &match made {
                    Ok(note) => format!("spawned wrote for {}", note.tenant_id),
                    Err(error) => format!("spawned refused {}", name_of(&error)),
                },
            );
        })
        .await
        .unwrap();
        let committed = tag.clone();
        laravel::db::transaction(async |tx| {
            tx.after_commit(move || async move {
                saw(
                    &committed,
                    &format!("after_commit key={:?}", tenancy::current_key()),
                );
                Ok(())
            })
            .await
        })
        .await
    })
    .await??;
    Ok("visited".into())
}

/// Ask another tenant's agent, with the framework's own stream.
#[ai::tool]
async fn ask_other(agent: &Clerk, other: String) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    let reply = tenancy::run(&Team(other), async move {
        ai::agent("inner")
            .prompt("Go")
            .on_step_start(move |_| {
                saw(&tag, &format!("inner key={:?}", tenancy::current_key()));
                std::future::ready(())
            })
            .stream()
            .finish()
            .await
    })
    .await??;
    Ok(reply.output)
}

/// Central work in a tool that starts a plain task.
#[ai::tool]
async fn go_central(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    tenancy::central(async move {
        laravel::task::spawn(async move {
            saw(
                &tag,
                &format!(
                    "central task key={:?} checked={:?}",
                    tenancy::current_key(),
                    tenancy::checked_key().map_err(|error| name_of(&error))
                ),
            );
        })
        .await
        .unwrap();
    })
    .await;
    Ok("central".into())
}

/// Panic, as a bug in a tool does.
#[ai::tool]
async fn crash(_agent: &Clerk) -> laravel::Result<String> {
    panic!("a tool panics on purpose")
}

/// Take a while, then ask whose tenant it is and read its notes.
#[ai::tool]
async fn dawdle(agent: &Clerk) -> laravel::Result<String> {
    saw(&agent.tag, "dawdling");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let bodies = Note::for_tenant()?.pluck(Note::body).await?;
    saw(
        &agent.tag,
        &format!("read {bodies:?} as {}", tenancy::require_key()?),
    );
    Ok("done".into())
}

/// Another tenant's agent, streamed as it should be, inside this one's tool. Its stream is read
/// here, after the other tenant's scope has ended.
#[ai::tool]
async fn relay(agent: &Clerk, other: String) -> laravel::Result<String> {
    let tag = format!("{}-relayed", agent.tag);
    let inner = tenancy::run(&Team(other), async {
        tenant_ai::stream(Clerk { tag }.prompt("Go"))
    })
    .await?;
    let reply = inner.finish().await?;
    saw(
        &agent.tag,
        &format!("after, still {}", tenancy::require_key()?),
    );
    Ok(reply.output)
}

/// A task with the scope, as the documentation asks for, that outlives the stream.
#[ai::tool]
async fn keep(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    tenancy::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let read = async { Note::for_tenant()?.pluck(Note::body).await }.await;
        saw(
            &tag,
            &format!("kept {:?} {:?}", tenancy::current_key(), read.ok()),
        );
    });
    Ok("kept".into())
}

/// Run `Tidy` now, as a plain job (`{tag}-plain`) and as one with its tenant (`{tag}-aware`).
async fn tidy_both_ways(tag: &str) -> laravel::Result<()> {
    laravel::queue::dispatch_sync(Tidy {
        tag: format!("{tag}-plain"),
    })
    .await?;
    laravel::queue::dispatch_sync(TidyAsTenant {
        tag: format!("{tag}-aware"),
        tenant: JobTenant::require()?,
    })
    .await
}

/// A plain task that runs jobs inline while the reply is being written.
#[ai::tool]
async fn delegate(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    laravel::task::spawn(async move {
        // Without a stream around it the task has no tenant, so only the plain one can be made.
        let _ = tidy_both_ways(&tag).await;
    })
    .await
    .unwrap();
    Ok("delegated".into())
}

/// A plain task that runs a job inline after the reply is complete.
#[ai::tool]
async fn linger_and_tidy(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    laravel::task::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tidy_both_ways(&tag).await;
    });
    Ok("left".into())
}

/// Raw statements a task that outlived its stream must not get through, then one it may.
const RAW: &[&str] = &[
    "UPDATE notes SET body = 'raw'",
    "UPDATE notes SET body = 'raw' WHERE tenant_id <> ''",
    "UPDATE notes SET body = 'raw' WHERE tenant_id = '' OR 1 = 1",
    "UPDATE notes SET body = 'raw' WHERE NOT (tenant_id = '')",
    "UPDATE notes SET body = 'raw' WHERE (tenant_id = '') = (1 = 0)",
    "UPDATE notes SET tenant_id = '' WHERE tenant_id = ''",
    "INSERT INTO notes (tenant_id, body) VALUES ('', 'raw')",
    "DELETE FROM notes",
    "DELETE FROM notes WHERE id > 0",
];

#[ai::tool]
async fn linger_raw(agent: &Clerk) -> laravel::Result<String> {
    let tag = agent.tag.clone();
    laravel::task::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        for sql in RAW {
            let ran = laravel::db::default_connection()
                .unwrap()
                .query(*sql)
                .statement()
                .await;
            saw(
                &tag,
                &format!("{} {sql}", if ran.is_ok() { "RAN" } else { "refused" }),
            );
        }
        saw(&tag, "end");
    });
    Ok("left".into())
}

#[ai::agent]
impl Agent for Clerk {
    fn instructions(&self) -> String {
        "Keep the tenant's notes.".into()
    }

    fn tools(&self) -> Tools<Self> {
        ai::tools![
            tidy,
            file,
            linger,
            visit,
            ask_other,
            go_central,
            crash,
            dawdle,
            relay,
            keep,
            delegate,
            linger_and_tidy,
            linger_raw
        ]
    }
}

/// An agent that runs jobs inline before its reply starts.
struct Historian {
    tag: String,
}

#[ai::agent]
impl Agent for Historian {
    fn instructions(&self) -> String {
        "Remember.".into()
    }

    async fn messages(&self) -> laravel::Result<Vec<Message>> {
        tidy_both_ways(&self.tag).await?;
        Ok(Vec::new())
    }
}

/// An application whose central database is `central`.
fn app(url: &str, central: &str, mode: Mode) -> Application {
    database_builder_on(url, &with_database_name(url, central), move |config| {
        config.mode = mode;
        config.connection_cache_size = std::num::NonZeroUsize::MIN;
        config.central_domains = vec!["example.test".into()];
    })
    .with_config(|config, _| {
        let mut ai = laravel::config::ai::Ai::default();
        ai.add_provider(
            "openai",
            laravel::config::ai::OpenAi::with_api_key("test").base_url("https://ai.test/v1"),
        );
        config.set(ai);
        // Queued listeners and jobs run inline.
        config.queue.default = "sync".into();
        config
            .cache
            .add_store("shared", laravel::config::cache::StoreConfig::Memory);
    })
    .with_events(|events, _config| {
        events.listen(on_filed);
    })
    .with_services(|app| {
        app.instance(Tenants::new(teams()));
        app.instance(
            TenantMigrations::new()
                .add(
                    "0001_conversations",
                    tenant_migration!(create_conversations),
                )
                .add("0002_notes", tenant_migration!(create_notes)),
        );
    })
    .with_routing(|routing, _config| {
        routing.routes(|route| {
            route
                .middleware(InitializeTenancy::new(HeaderResolver::new(), teams()))
                .group(|route| {
                    route.get("/", async || "ok");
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
                        create_conversations(tx).await?;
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

async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// Run `tool` once as `team`, awaited in the scope and streamed, and return what each saw.
async fn both_ways(team: &Team, tool: &str, args: serde_json::Value) -> [Vec<String>; 2] {
    let script = || [Reply::call(tool, args.clone()), Reply::text("done")];
    let (awaited, streamed) = (unique_key("awaited"), unique_key("streamed"));
    {
        let _fake = Clerk::fake().script(script());
        as_tenant(team, async {
            Clerk {
                tag: awaited.clone(),
            }
            .prompt("Go")
            .await
            .unwrap();
        })
        .await;
    }
    {
        let _fake = Clerk::fake().script(script());
        let stream = as_tenant(team, async {
            tenant_ai::stream(
                Clerk {
                    tag: streamed.clone(),
                }
                .prompt("Go"),
            )
        })
        .await;
        stream.finish().await.unwrap();
    }
    [seen(&awaited), seen(&streamed)]
}

async fn bodies(team: &Team) -> Vec<String> {
    as_tenant(team, async {
        Note::for_tenant().unwrap().pluck(Note::body).await.unwrap()
    })
    .await
}

in_both_modes! {
    /// A job run inline by a tool. Awaited in the scope, `tenancy` still knows the tenant, so
    /// tenant tables are guarded (`how-isolation-works.md`, "Jobs run inline"). Streamed, the job
    /// must be guarded the same way.
    a_job_run_inline_by_a_streamed_tool_is_still_guarded(_app, a, b) {
        let [awaited, streamed] = both_ways(a, "tidy", json!({})).await;
        assert_eq!(bodies(b).await, [format!("note of {}", b.0)], "tenant b's note was changed by tenant a's stream");
        assert_eq!(streamed, awaited);
    }

    /// The same for a queued listener on the `sync` connection.
    a_queued_listener_run_inline_by_a_streamed_tool_is_still_guarded(_app, a, b) {
        let [awaited, streamed] = both_ways(a, "file", json!({})).await;
        assert_eq!(bodies(b).await, [format!("note of {}", b.0)], "tenant b's note was changed by tenant a's stream");
        assert_eq!(streamed, awaited);
    }

    /// `ai::stream`'s documentation: a task a tool starts "has the tenant only until the stream
    /// ends, and tenant helpers refuse it after that", never "taken for central code".
    a_task_that_outlives_its_stream_cant_write_every_tenants_rows(_app, a, b) {
        let tag = unique_key("linger");
        let _fake = Clerk::fake().script([Reply::call("linger", json!({})), Reply::text("done")]);
        let stream = as_tenant(a, async {
            tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go"))
        })
        .await;
        stream.finish().await.unwrap();
        eventually("the task ends", || !seen(&tag).is_empty()).await;
        assert_eq!(bodies(b).await, [format!("note of {}", b.0)], "tenant b's note was changed by tenant a's task");
    }

    /// A plain task started while a tool works as tenant b has no scope. It must be refused, as
    /// everywhere else, not run as the tenant of the stream around it.
    a_task_started_as_another_tenant_isnt_the_streams_tenant(_app, a, b) {
        let [awaited, streamed] = both_ways(a, "visit", json!({ "other": b.0 })).await;
        assert!(!bodies(a).await.iter().any(|body| body.contains("other tenant")),
            "tenant b's work was stored as tenant a's: {:?}", bodies(a).await);
        assert_eq!(streamed, awaited);
    }

    /// The framework's own stream, started while a tool works as tenant b.
    an_inner_stream_started_as_another_tenant_isnt_the_outer_streams_tenant(_app, a, b) {
        let _inner = ai::fake().reply::<AnonymousAgent>("inner").reply::<AnonymousAgent>("inner");
        let [awaited, streamed] = both_ways(a, "ask_other", json!({ "other": b.0 })).await;
        assert_eq!(streamed, ["inner key=None"], "tenant b's agent ran as tenant a");
        assert_eq!(streamed, awaited);
    }

    /// Central work in a tool that starts a plain task: central elsewhere.
    a_task_started_centrally_isnt_the_streams_tenant(_app, a, _b) {
        let [awaited, streamed] = both_ways(a, "go_central", json!({})).await;
        assert_eq!(streamed, awaited);
    }

    /// The stream's task can't be marked before the agent's `messages` runs, and a job run inline
    /// there gets a fresh context. So a plain one is taken for central code; one with
    /// `TenantAware` brings its tenant along.
    known_limit_a_plain_job_run_inline_by_messages_has_no_tenant(_app, a, _b) {
        let tag = unique_key("messages");
        let _fake = Historian::fake().script([Reply::text("done")]);
        let stream = as_tenant(a, async {
            tenant_ai::stream(Historian { tag: tag.clone() }.prompt("Go"))
        })
        .await;
        stream.finish().await.unwrap();
        assert!(seen(&format!("{tag}-plain"))[0].starts_with("key=none "));
        assert!(seen(&format!("{tag}-aware"))[0].starts_with(&format!("key={} ", a.0)));
    }

    /// The same in an `on_start` hook the application added: it runs before the package's.
    known_limit_a_plain_job_run_inline_by_an_on_start_hook_has_no_tenant(_app, a, _b) {
        let tag = unique_key("hook");
        let _fake = Clerk::fake().script([Reply::text("done")]);
        let job = tag.clone();
        let prompt = Clerk { tag: tag.clone() }.prompt("Go").on_start(move |_, _, _| {
            let job = job.clone();
            async move { tidy_both_ways(&job).await.unwrap() }
        });
        as_tenant(a, async { tenant_ai::stream(prompt) }).await.finish().await.unwrap();
        assert!(seen(&format!("{tag}-plain"))[0].starts_with("key=none "));
        assert!(seen(&format!("{tag}-aware"))[0].starts_with(&format!("key={} ", a.0)));
    }

    /// A plain task has the stream's tenant, but a plain job it runs inline has none. It hasn't
    /// without a stream either.
    known_limit_a_plain_job_run_inline_by_a_plain_task_has_no_tenant(_app, a, _b) {
        let script = || [Reply::call("delegate", json!({})), Reply::text("done")];
        let (awaited, streamed) = (unique_key("awaited"), unique_key("streamed"));
        let _fake = Clerk::fake().script(script()).script(script());
        as_tenant(a, async { Clerk { tag: awaited.clone() }.prompt("Go").await.unwrap() }).await;
        as_tenant(a, async { tenant_ai::stream(Clerk { tag: streamed.clone() }.prompt("Go")) })
            .await.finish().await.unwrap();
        for tag in [&awaited, &streamed] {
            assert!(seen(&format!("{tag}-plain"))[0].starts_with("key=none "), "{tag}");
        }
        assert!(seen(&format!("{streamed}-aware"))[0].starts_with(&format!("key={} ", a.0)));
    }

    /// Nor does it once the reply is complete, though the task's own writes are refused then.
    known_limit_a_plain_job_run_inline_by_a_task_that_outlives_its_stream_has_no_tenant(_app, a, _b) {
        let tag = unique_key("late");
        let _fake = Clerk::fake().script([Reply::call("linger_and_tidy", json!({})), Reply::text("done")]);
        as_tenant(a, async { tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go")) })
            .await.finish().await.unwrap();
        eventually("the job ends", || !seen(&format!("{tag}-plain")).is_empty()).await;
        assert!(seen(&format!("{tag}-plain"))[0].starts_with("key=none "));
    }

    /// Raw writes from a task that outlived its stream.
    raw_writes_after_the_stream_change_no_tenants_rows(_app, a, b) {
        let tag = unique_key("raw");
        let _fake = Clerk::fake().script([Reply::call("linger_raw", json!({})), Reply::text("done")]);
        as_tenant(a, async { tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go")) })
            .await.finish().await.unwrap();
        eventually("the task ends", || seen(&tag).contains(&"end".to_owned())).await;
        assert_eq!(bodies(a).await, [format!("note of {}", a.0)], "{:#?}", seen(&tag));
        assert_eq!(bodies(b).await, [format!("note of {}", b.0)], "{:#?}", seen(&tag));
    }

    /// Attacks that hold: kept so the coverage is known.
    a_stream_lets_its_scope_go_however_it_ends(_app, a, _b) {
        // A tool that panics.
        {
            let _fake = Clerk::fake().script([Reply::call("crash", json!({})), Reply::text("done")]);
            let stream = as_tenant(a, async { tenant_ai::stream(Clerk { tag: unique_key("c") }.prompt("Go")) }).await;
            // Whether the reply ends in an error is the framework's to say.
            let _ = stream.finish().await;
        }
        eventually("a panic lets go", || tenant_ai::__streaming(&a.0) == 0).await;
        // Never read, then dropped.
        for _ in 0..50 {
            let _fake = Clerk::fake().script([Reply::text("done")]);
            let stream = as_tenant(a, async { tenant_ai::stream(Clerk { tag: unique_key("n") }.prompt("Go")) }).await;
            drop(stream);
        }
        eventually("unread streams let go", || tenant_ai::__streaming(&a.0) == 0).await;
    }

    a_running_streams_connection_isnt_evicted(_app, a, b) {
        let tag = unique_key("evict");
        let _fake = Clerk::fake().script([Reply::call("dawdle", json!({})), Reply::text("done")]);
        let stream = as_tenant(a, async { tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go")) }).await;
        let reading = tokio::spawn(async move { stream.finish().await.map(|reply| reply.output) });
        eventually("the tool starts", || seen(&tag).contains(&"dawdling".to_owned())).await;
        // More tenants than the registry keeps, over and over.
        for _ in 0..20 {
            as_tenant(b, async { Note::for_tenant().unwrap().count().await.unwrap() }).await;
        }
        reading.await.unwrap().unwrap();
        assert_eq!(seen(&tag)[1], format!("read {:?} as {}", [format!("note of {}", a.0)], a.0));
        eventually("the scope is let go", || tenant_ai::__streaming(&a.0) == 0).await;
    }

    a_tenants_stream_in_another_tenants_tool_stays_its_own(_app, a, b) {
        let tag = unique_key("relay");
        let _fake = Clerk::fake()
            .script([Reply::call("relay", json!({ "other": b.0 })), Reply::text("outer")])
            .script([Reply::call("dawdle", json!({})), Reply::text("inner")]);
        let stream = as_tenant(a, async { tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go")) }).await;
        stream.finish().await.unwrap();
        assert_eq!(seen(&tag), [format!("after, still {}", a.0)]);
        assert_eq!(seen(&format!("{tag}-relayed"))[1], format!("read {:?} as {}", [format!("note of {}", b.0)], b.0));
        eventually("both let go", || tenant_ai::__streaming(&a.0) + tenant_ai::__streaming(&b.0) == 0).await;
    }

    a_task_spawned_with_the_scope_keeps_it_after_the_stream(_app, a, _b) {
        let tag = unique_key("keep");
        let _fake = Clerk::fake().script([Reply::call("keep", json!({})), Reply::text("done")]);
        let stream = as_tenant(a, async { tenant_ai::stream(Clerk { tag: tag.clone() }.prompt("Go")) }).await;
        stream.finish().await.unwrap();
        eventually("the task ends", || !seen(&tag).is_empty()).await;
        assert_eq!(seen(&tag), [format!("kept {:?} {:?}", Some(&a.0), Some([format!("note of {}", a.0)]))]);
    }
}
