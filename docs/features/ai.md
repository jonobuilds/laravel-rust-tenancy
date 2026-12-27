# AI SDK

## Introduction

Laravel Rust's AI SDK gives you agents that call tools, stored conversations, streamed replies, generated images and embeddings. Used inside a tenant, an agent's tools should read that tenant's data, and its conversations should be that tenant's.

A prompt you await does that already: it runs in your handler's task, so it runs as the tenant. This page covers the rest: streamed replies, the conversation tables, and the files and embeddings the SDK stores.

## Turning it on {#turning-it-on}

```toml
laravel = { package = "laravel-rust", version = "=0.5.0", default-features = false, features = ["ai", "database-postgres"] }
laravel-rust-tenancy = { version = "0.5.0-beta.1", features = ["ai"] }
```

The package's `ai` feature adds the `laravel_rust_tenancy::ai` module, and turns on the framework's `ai` feature. It's off by default.

## Prompting as the tenant {#prompting-as-the-tenant}

```rust no_run
use laravel::ai::{self, Agent};

async fn summarise() -> laravel::Result<String> {
    // Its tools run as the current tenant.
    let reply = ai::agent("You summarise the tenant's projects.")
        .prompt("What changed this week?")
        .await?;
    Ok(reply.output)
}
```

You don't need the package here. The prompt, its tools, its hooks and the conversation it stores all run in the tenant scope you awaited it in. In a tool, read tenant data as you would in a handler: `Project::for_tenant()?`.

## Streaming a reply {#streaming}

```rust no_run
use laravel::ai::{self, Agent};
use laravel::http::IntoResponse;
use laravel_rust_tenancy::{ai as tenant_ai, tenancy};

async fn chat(message: String) -> impl IntoResponse {
    let prompt = ai::agent("You help the tenant's support team.").prompt(message);

    tenant_ai::stream(prompt).on_finish(|response| async move {
        // Still as the tenant, once the reply is complete.
        let key = tenancy::require_key()?;
        println!("{key} used {} tokens", response.usage.output_tokens);
        Ok(())
    })
}
```

Use `ai::stream(prompt)` in place of the prompt's own `.stream()`. It returns server-sent events in Laravel's format. For a frontend library, add `.vercel()` for the Vercel AI SDK or `.ag_ui()` for AG-UI, as on the framework's stream.

::: danger A prompt's own `.stream()` has no tenant.
It starts a task of its own, which runs after your handler has returned. Its tools and its stored conversation then run as central code, or fail, and in single-database mode a tool that doesn't use `for_tenant()` reads every tenant's rows. Use `ai::stream` for every prompt inside a tenant.
:::

Everything the stream runs keeps the tenant it was started as: the agent's `messages`, tools and hooks, the conversation, and the `on_finish` and `on_abort` callbacks. It also keeps the [language](/features/running-commands#language) the handler had. If the browser disconnects, the stream is dropped and the model stops, as in Laravel.

A tool that starts background work needs [`tenancy::spawn`](/features/running-commands#spawned-tasks), as elsewhere.

## Broadcasting a reply {#broadcasting}

```rust no_run
use laravel::ai::{self, Agent};
use laravel_rust_tenancy::{ai as tenant_ai, broadcast};

async fn summarise_call(call: i64) -> laravel::Result<()> {
    let prompt = ai::agent("You summarise calls.").prompt("Summarise this call.");

    tenant_ai::stream(prompt)
        .broadcast(broadcast::private(&format!("calls.{call}"))?)
        .await?;
    Ok(())
}
```

A prompt's own `.broadcast(channel)` streams too, so it loses the tenant, even in a tenant's job. Broadcast an `ai::stream` instead, on a [tenant channel](/features/broadcasting).

## Storing conversations {#conversations}

The SDK keeps conversations in two tables, `agent_conversations` and `agent_conversation_messages`, on the default connection. Where they belong depends on the mode.

### In each tenant's database {#conversation-tables}

In database-per-tenant mode, create them in a [tenant migration](/database/migrations#writing-a-tenant-migration), so each tenant's conversations are in its own database:

```rust no_run
// database/tenant_migrations/2026_12_22_000001_create_agent_conversations_tables.rs
laravel::ai::tables!();
```

Then use `for_user(&user)` as the framework documents. A conversation's ID from `acme` is a `404` in `globex`, even when both have a user 1.

Don't create them centrally in this mode: a tenant's prompt looks in the tenant's database.

### On MySQL {#mysql}

`laravel::ai::tables!()` fails on MySQL with Laravel Rust 0.5.0: two of its index names are longer than the 64 characters MySQL allows. It's [fixed](https://github.com/laravel/rust-framework/pull/1406) for the next release. Until then, write the migration out, with shorter names. This one is for tenant and central migrations alike:

```rust no_run
use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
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
```

If you already ran the macro there, MySQL kept the first table, since it can't roll back a `CREATE TABLE`. Drop `agent_conversations`, and for a tenant migration, [clear its partial record](/database/mysql#migrations-mysql-can-t-roll-back-schema-changes).

### In a single database {#single-database}

```rust no_run
use laravel::ai::{self, Agent};
use laravel_rust_tenancy::ai as tenant_ai;

async fn ask(user_id: i64, conversation: Option<String>) -> laravel::Result<String> {
    let reply = ai::agent("You help the tenant's support team.")
        .conversation(conversation, tenant_ai::participant(("users", user_id))?)
        .prompt("What's new?")
        .await?;
    Ok(reply.output)
}
```

In [single-database mode](/single-database) every tenant's conversations share the tables, which have no tenant column. Laravel checks only that the participant matches, so where `("users", 1)` exists in two tenants, one can resume the other's conversation.

`ai::participant(owner)` puts the tenant in the participant's type, `tenant:acme:users`, so a conversation can be resumed only in the tenant that started it. It takes what `for_user` takes: a model or a `(type, id)` pair. Use it for every conversation in this mode, even where user IDs are unique, so that [pruning](#pruning) knows whose they are. In database-per-tenant mode it changes nothing, so code for both modes can always use it.

::: danger Read the tables through the participant too.
A query of your own on `agent_conversations`, such as a list of past chats, sees every tenant's. Filter it on both parts of `ai::participant(..)`, and read messages only for conversations found that way.
:::

If you already store conversations with a plain participant, they're a `404` through `ai::participant`. Give them their tenant in a central migration, from the users they belong to. This needs user IDs that are unique across tenants. On PostgreSQL and SQLite:

```sql
UPDATE agent_conversations
SET participant_type = (
    SELECT 'tenant:' || users.tenant_id || ':users'
    FROM users
    WHERE CAST(users.id AS varchar(255)) = agent_conversations.participant_id
)
WHERE participant_type = 'users'
  AND EXISTS (
    SELECT 1 FROM users WHERE CAST(users.id AS varchar(255)) = agent_conversations.participant_id
  );
```

On MySQL:

```sql
UPDATE agent_conversations
JOIN users ON users.id = CAST(agent_conversations.participant_id AS UNSIGNED)
SET agent_conversations.participant_type = CONCAT('tenant:', users.tenant_id, ':users')
WHERE agent_conversations.participant_type = 'users';
```

### Pruning old conversations {#pruning}

```rust no_run
use std::num::NonZeroUsize;

use laravel::time::ToSpan as _;
use laravel_rust_tenancy::{Tenants, ai as tenant_ai};

async fn prune(tenants: &Tenants) -> laravel::Result<()> {
    tenants
        .run_each(NonZeroUsize::new(100).unwrap(), |_key| async {
            tenant_ai::prune_conversations(90.days()).await?;
            Ok(())
        })
        .await?
        .into_result()
}
```

`ai::prune_conversations` deletes the current tenant's old conversations and their messages, in either mode. Run it for every tenant, from a [scheduled task](/features/running-commands#scheduled-tasks-for-tenants).

The framework's own `prune_conversations` deletes every old conversation in the database it runs on. In single-database mode that's every tenant's, whichever tenant calls it.

## Files, embeddings and search {#files-embeddings-and-search}

- **Files.** The SDK reads and writes files at the path you give it, on the disk itself. Pass the tenant's path from [`storage::path`](/features/storage#using-a-tenant-s-disk): `image.store(storage::path("generated")?)`, and `Attachment::from_storage(storage::path("brief.pdf")?)`. A plain path is shared by every tenant.
- **Cached embeddings** go to your default cache store, so with a [`TenantStore`](/features/cache#tenantstore) each tenant has its own. A store you name with `AI_EMBEDDINGS_CACHE_STORE` or `.cache_store(..)` must be a `TenantStore` too. In a shared one, whether a text was already embedded, and so how fast the reply is, says that some tenant has used it.
- **Similarity search.** In single-database mode, `tools::similarity_search` searches every tenant's rows. Use `tools::similarity_search_using`, and start its query with the model's `for_tenant()`:

```rust no_run
use laravel::ai::{self, Tool, tools};
use laravel::db::Vector;
use laravel::model::model;
use laravel_rust_tenancy::belongs_to_tenant;
use laravel_rust_tenancy::models::TenantModel as _;

#[model(hooks)]
pub struct Document {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
    pub embedding: Vector,
}

belongs_to_tenant!(Document, tenant_id);

fn search_documents<A>() -> Tool<A> {
    tools::similarity_search_using(
        "search_documents",
        "Search the tenant's documents.",
        |query| async move {
            Document::for_tenant()?
                .similar_to(Document::embedding, query, 0.5)
                .limit(5)
                .pluck(Document::title)
                .await
        },
    )
}
```

## Under the hood

### How a stream keeps its tenant {#how-a-stream-keeps-its-tenant}

The framework starts a stream's task inside `.stream()`, from the current context, with nowhere for a package to wrap it. So `ai::stream` gives the task's own copy of the context a mark, and the package looks the tenant scope up from the mark when the task has none of its own. The mark is on that copy only. It works for as long as the task, or the stream you hold, is alive.

A job or listener run inline gets a fresh context, without the mark, so the package also knows the stream's own task. A tool that works as another tenant, or as central code, loses the mark while it does, so nothing it starts there takes the stream's tenant.

Work that outlives the stream, such as a `laravel::task::spawn` started by a tool, still has the mark, but it no longer finds a scope: tenant helpers fail with `NoTenant` rather than run as central code, and in single-database mode so does an unchecked write to a tenant table. The tenant's connection isn't evicted while the stream runs.

### What it doesn't carry {#limits}

- **The `tenant` span.** Log lines from a streamed agent's tools have the `tenant` [label](/features/logs-and-errors), but not the span, because the task is the framework's.
- **Inline jobs.** A plain job that a streamed tool runs with `dispatch_sync` is handled as [anywhere in a tenant's scope](/features/queued-jobs#jobs-run-inline): in database-per-tenant mode, tenant helpers refuse it. Give every tenant job [`TenantAware`](/features/running-commands#inline-jobs), which carries its tenant everywhere. In three places a plain one has no tenant at all, so it runs as central code, and in single-database mode nothing stops it writing every tenant's rows:
  - in your agent's `messages`, which runs before the package knows the stream's task;
  - in an `on_start` hook you added, for the same reason;
  - in a task a tool started with `laravel::task::spawn`, as without a stream. Use [`tenancy::spawn`](/features/running-commands#spawned-tasks).

### Tests

`tests/ai.rs` covers all of this in both modes, on PostgreSQL, MySQL and SQLite. The tests named `known_limit_…` pin what the framework does without the package: a plain stream has no tenant, plain participants are shared, and the tables macro fails on MySQL. `tests/review10_ai.rs` attacks the stream's scope: inline jobs, other tenants' work inside a tool, and work that outlives the stream.
