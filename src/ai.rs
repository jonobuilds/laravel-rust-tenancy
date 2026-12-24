//! Laravel's AI SDK as the current tenant.
//!
//! Needs the `ai` feature, which turns on the framework's own.
//!
//! `agent.prompt("…").await` runs in the caller's task, so it already runs as the tenant: its
//! tools, its hooks and the conversation it stores. What this module adds is for what doesn't:
//!
//! - **Streams.** `.stream()` starts a task of its own, without the tenant. [`stream`] keeps it.
//! - **Conversations in single-database mode.** The conversation tables have no tenant column, so
//!   two tenants' user 1 are the same participant. [`participant`] tells them apart, and
//!   [`prune_conversations`] prunes only the current tenant's.
//!
//! Database-per-tenant mode keeps conversations in each tenant's database: create the tables in a
//! tenant migration. See the documentation page "AI SDK" for that, and for files, embeddings and
//! broadcasting.

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use laravel::ai::{Agent, Event, Participant, PendingPrompt, Response, Stream};
use laravel::broadcast::Channel;
use laravel::db::col;
use laravel::http::IntoResponse;
use laravel::time::{Timestamp, ZonedDateTimeArithmetic};
use serde::Serialize;

use crate::config::with_config;
use crate::tenancy::handover::Handover;
use crate::{Mode, TenancyError, TenantKey, tenancy};

/// Stream a prompt as the current tenant: use it in place of the prompt's own `.stream()`.
///
/// **`.stream()` starts a task of its own, which runs after the handler has returned and has no
/// tenant.** In it, the agent's tools fail with [`TenancyError::NoTenant`] or
/// [`TenancyError::TenantConnectionWithoutTenant`], and in single-database mode a tool that
/// doesn't ask for the tenant reads every tenant's rows. The prompt's own `.broadcast(channel)`
/// streams too, so it loses the tenant as well, even in a tenant's job:
/// use `ai::stream(prompt).broadcast(channel)`.
///
/// With this, everything the prompt runs is in the scope `stream` was called in: the agent's
/// `messages`, tools and hooks, the events the SDK dispatches, the conversation it stores, and the
/// [`on_finish`](AgentStream::on_finish) and [`on_abort`](AgentStream::on_abort) callbacks. The
/// tenant's connection isn't evicted while it streams. Outside any scope it does what `.stream()`
/// does.
///
/// ```no_run
/// use laravel::ai::{self, Agent};
/// use laravel::http::IntoResponse;
/// use laravel_rust_tenancy::{ai as tenant_ai, tenancy};
///
/// async fn chat() -> impl IntoResponse {
///     let prompt = ai::agent("You help the tenant's support team.").prompt("What's new?");
///
///     tenant_ai::stream(prompt).on_finish(|response| async move {
///         // Once the reply is complete, still as the tenant.
///         let key = tenancy::require_key()?;
///         println!("{key} used {} tokens", response.usage.output_tokens);
///         Ok(())
///     })
/// }
/// ```
///
/// Log lines from the agent's tools keep the `tenant` label, but not the
/// [`tenant` span](tenancy#the-tenant-span): the task is the framework's.
///
/// A tool that starts a task of its own needs [`tenancy::spawn`], as elsewhere. A task started
/// with `laravel::task::spawn` has the tenant only until the stream ends, and tenant helpers
/// refuse it after that, as does the single-database write guard.
///
/// A job run inline (`dispatch_sync`, a queued listener on `sync`) starts in a fresh context, and
/// has no tenant when it's run by the agent's `messages`, by an `on_start` hook, or by a task a
/// tool started with `laravel::task::spawn`. In single-database mode nothing guards its writes.
/// Give it [`TenantAware`](crate::jobs::TenantAware), as every tenant job needs.
pub fn stream<A: Agent>(prompt: PendingPrompt<A>) -> AgentStream<A::Output> {
    let Some(handover) = Handover::of_current_scope() else {
        return AgentStream {
            inner: prompt.stream(),
            handover: None,
        };
    };
    // The task drops the prompt when it ends, and the callback with it, so the scope is held for
    // as long as the task runs, whatever becomes of the stream.
    let held = Arc::clone(&handover);
    let own_task = OnceLock::new();
    let prompt = prompt.on_start(move |_, _, _| {
        own_task.get_or_init(|| held.own_task());
        ready(())
    });
    AgentStream {
        inner: handover.start(|| prompt.stream()),
        handover: Some(handover),
    }
}

/// A streamed reply that keeps the tenant it was started as. See [`stream`].
///
/// Return it from a handler for a server-sent events response, in Laravel's format or with
/// [`vercel`](Self::vercel) or [`ag_ui`](Self::ag_ui). Or read its events, as a
/// [`Stream`](laravel::stream::Stream). Dropping it stops the model and any further tool calls.
#[must_use = "a stream does nothing unless it's returned or read"]
pub struct AgentStream<T = String> {
    inner: Stream<T>,
    handover: Option<Arc<Handover>>,
}

impl<T> std::fmt::Debug for AgentStream<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AgentStream").field(&self.inner).finish()
    }
}

impl<T: Send + 'static> AgentStream<T> {
    /// Run a callback as the tenant once the reply is complete. It doesn't run if the client
    /// disconnects first.
    pub fn on_finish<F, Fut>(self, callback: F) -> Self
    where
        F: FnOnce(Response<T>) -> Fut + Send + 'static,
        Fut: Future<Output = laravel::Result<()>> + Send + 'static,
    {
        let Self { inner, handover } = self;
        let inner = match &handover {
            Some(handover) => {
                let handover = Arc::clone(handover);
                inner.on_finish(move |response| {
                    handover.enter(async move { callback(response).await })
                })
            }
            None => inner.on_finish(callback),
        };
        Self { inner, handover }
    }

    /// Run a callback as the tenant if the stream is dropped before the reply is complete.
    pub fn on_abort<F>(self, callback: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        let Self { inner, handover } = self;
        let inner = match &handover {
            Some(handover) => {
                let handover = Arc::clone(handover);
                inner.on_abort(move || handover.enter_sync(callback))
            }
            None => inner.on_abort(callback),
        };
        Self { inner, handover }
    }

    /// Answer in the Vercel AI SDK's UI message stream protocol, for frontends with `useChat`.
    pub fn vercel(self) -> Self {
        Self {
            inner: self.inner.vercel(),
            ..self
        }
    }

    /// Answer in the Agent User Interaction (AG-UI) protocol.
    pub fn ag_ui(self) -> Self {
        Self {
            inner: self.inner.ag_ui(),
            ..self
        }
    }

    /// Read the stream to its end, and return the reply.
    ///
    /// # Errors
    ///
    /// Any error of the prompt, or of the `on_finish` callback.
    pub async fn finish(self) -> laravel::Result<Response<T>>
    where
        T: Clone,
    {
        self.inner.finish().await
    }

    /// Read the stream to its end, broadcasting each event to `channel`, and return the reply.
    /// Name the channel with [`broadcast::private`](crate::broadcast::private) or
    /// [`presence`](crate::broadcast::presence), which make it the tenant's own.
    ///
    /// ```no_run
    /// use laravel::ai::{self, Agent};
    /// use laravel_rust_tenancy::{ai as tenant_ai, broadcast};
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let prompt = ai::agent("You summarise calls.").prompt("Summarise call 42.");
    ///
    /// tenant_ai::stream(prompt).broadcast(broadcast::private("calls.42")?).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Any error of the prompt, of broadcasting an event, or of the `on_finish` callback.
    pub async fn broadcast(self, channel: Channel) -> laravel::Result<Response<T>>
    where
        T: Serialize + Clone,
    {
        self.inner.broadcast(channel).await
    }

    /// [`broadcast`](Self::broadcast), without the events named in `except`.
    ///
    /// # Errors
    ///
    /// As [`broadcast`](Self::broadcast).
    pub async fn broadcast_except(
        self,
        channel: Channel,
        except: &[&str],
    ) -> laravel::Result<Response<T>>
    where
        T: Serialize + Clone,
    {
        self.inner.broadcast_except(channel, except).await
    }
}

impl<T: Send + 'static> laravel::stream::Stream for AgentStream<T> {
    type Item = laravel::Result<Event<T>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl<T: Serialize + Clone + Send + 'static> IntoResponse for AgentStream<T> {
    fn into_response(self) -> laravel::http::Response {
        self.inner.into_response()
    }
}

/// The current tenant's participant for `owner`, for the agent's `for_user`.
///
/// `agent.for_user(&user)` stores a conversation under the user's type and ID, such as
/// `("users", 1)`. In single-database mode every tenant's conversations are in one table with no
/// tenant column, so where IDs can repeat between tenants, one tenant's user 1 can resume the
/// other's conversation. This puts the tenant in the type, `tenant:{key}:users`, so a conversation
/// can only be resumed in the tenant that started it: elsewhere it's a 404. Use it for every
/// conversation in that mode, also where IDs are unique, so that [`prune_conversations`] knows
/// whose they are.
///
/// In database-per-tenant mode each tenant has its own table, and this is `owner` as it is.
///
/// ```no_run
/// use laravel::ai::{self, Agent};
/// use laravel_rust_tenancy::ai as tenant_ai;
///
/// # async fn example(user_id: i64, conversation: Option<String>) -> laravel::Result<()> {
/// let reply = ai::agent("You help the tenant's support team.")
///     .conversation(conversation, tenant_ai::participant(("users", user_id))?)
///     .prompt("What's new?")
///     .await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, and the errors of
/// [`tenancy::checked_key`].
pub fn participant(owner: impl Participant) -> laravel::Result<(String, String)> {
    let key = require_key()?;
    let (kind, id) = owner.participant_identity();
    Ok(match with_config(|config| config.mode)? {
        Mode::Database => (kind, id),
        Mode::SingleDatabase => (format!("{}{kind}", type_prefix(&key)), id),
    })
}

/// What a tenant's participant types start with in single-database mode. A key has no `:`, so no
/// tenant's prefix starts with another's.
fn type_prefix(key: &TenantKey) -> String {
    format!("tenant:{key}:")
}

fn require_key() -> laravel::Result<TenantKey> {
    tenancy::current_tenant_key()?.ok_or_else(|| TenancyError::NoTenant.into_error())
}

/// Delete the current tenant's conversations that haven't been used for `older_than`, with their
/// messages, and return how many were deleted.
///
/// The framework's `ai::prune_conversations` deletes every old conversation in the database. In
/// database-per-tenant mode that's the tenant's own, and this calls it. In single-database mode it's
/// every tenant's, so a tenant with a longer retention loses its conversations too. There this
/// deletes only those stored for this tenant's [`participant`]s. Conversations stored without
/// `participant` are left alone, as nothing says whose they are.
///
/// ```no_run
/// use std::num::NonZeroUsize;
///
/// use laravel::time::ToSpan as _;
/// use laravel_rust_tenancy::{Tenants, ai as tenant_ai};
///
/// # async fn example(tenants: &Tenants) -> laravel::Result<()> {
/// tenants
///     .run_each(NonZeroUsize::new(100).unwrap(), |_key| async {
///         tenant_ai::prune_conversations(90.days()).await?;
///         Ok(())
///     })
///     .await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// [`TenancyError::NoTenant`] outside a tenant scope, the errors of [`tenancy::checked_key`], and
/// any error of the database.
pub async fn prune_conversations(
    older_than: impl Into<ZonedDateTimeArithmetic>,
) -> laravel::Result<u64> {
    let key = require_key()?;
    if with_config(|config| config.mode)? == Mode::Database {
        return laravel::ai::prune_conversations(older_than).await;
    }
    let cutoff = laravel::now()
        .checked_sub(older_than)
        .map_err(|error| laravel::Error::msg(format!("invalid prune duration: {error}")))?
        .timestamp();
    let prefix = type_prefix(&key);
    let mut pruned = 0;
    let mut after = Some(String::new());
    while let Some(last) = after {
        let deleted;
        (deleted, after) = Box::pin(prune_page(&prefix, cutoff, &last)).await?;
        pruned += deleted;
    }
    Ok(pruned)
}

/// How many conversations [`prune_page`] deletes in one transaction.
const PRUNED_AT_ONCE: usize = 500;

/// Delete a page of the conversations older than `cutoff` whose participant type starts with
/// `prefix`: those with an ID after `last`. Returns how many it deleted, and the ID to go on from
/// if there may be more.
async fn prune_page(
    prefix: &str,
    cutoff: Timestamp,
    last: &str,
) -> laravel::Result<(u64, Option<String>)> {
    laravel::db::transaction(async |_tx| {
        // Locked, so a conversation resumed meanwhile is either seen as recent or waits.
        let page = laravel::db::table("agent_conversations")
            .select(["id", "participant_type"])
            .filter(col("participant_type").starts_with(prefix))
            .filter(col("updated_at").lt(cutoff))
            .filter(col("id").gt(last))
            .order_by(col("id"))
            .limit(PRUNED_AT_ONCE as u64)
            .lock_for_update()
            .get::<(String, String)>()
            .await?;
        let next = (page.len() == PRUNED_AT_ONCE)
            .then(|| page.last().map(|(id, _)| id.clone()))
            .flatten();
        // Exactly: the database may ignore case, or accents.
        let ids: Vec<String> = page
            .into_iter()
            .filter(|(_, kind)| kind.starts_with(prefix))
            .map(|(id, _)| id)
            .collect();
        if ids.is_empty() {
            return Ok((0, next));
        }
        laravel::db::table("agent_conversation_messages")
            .filter(col("conversation_id").is_in(ids.clone()))
            .delete()
            .await?;
        let deleted = laravel::db::table("agent_conversations")
            .filter(col("id").is_in(ids))
            .delete()
            .await?;
        Ok((deleted, next))
    })
    .await
}

/// How many streams hold the scope of the tenant `key`. For tests.
#[doc(hidden)]
#[must_use]
pub fn __streaming(key: &str) -> usize {
    crate::tenancy::handover::count(key)
}
