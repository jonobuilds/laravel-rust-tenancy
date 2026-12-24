//! Hands a tenant scope to a task the framework starts itself.
//!
//! `laravel::ai` runs a streamed prompt in a task of its own, started inside `.stream()` with
//! `tokio::spawn`. That task gets a copy of the caller's Laravel context, but not its task-local
//! scope, and nothing the caller does afterwards can reach into it. So the scope travels with the
//! context: while `.stream()` runs, the context holds a ticket, and [`scope`] finds the scope the
//! ticket stands for when a task has no scope of its own.
//!
//! The context has no place for a package's own values that belongs to one copy: its locals are
//! shared by every task of a request, where another tenant's scope may be running. What does
//! belong to one copy is the default connection of each `DatabaseManager`. So the ticket is the
//! default connection's name of a manager that only this module has, which has no connections.
//!
//! Two kinds of work need more than the ticket. A job or listener run inline (`dispatch_sync`, the
//! `sync` queue) gets a fresh context, without the ticket, so the stream's task is also known by
//! its ID ([`Handover::own_task`]). And work in another scope inside the stream must not hand
//! this one's ticket to the tasks it starts, so entering a scope takes the ticket away
//! ([`without`]).
//!
//! A ticket is good until its [`Handover`] is dropped. A task the stream started that outlives it
//! still holds the ticket, and is refused ([`ended`]) rather than taken for central code.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use futures_util::FutureExt as _;
use laravel::context::Context;
use laravel::db::DatabaseManager;
use laravel_workflow::context::Internals as _;

use super::{Mirror, SCOPE, Scope};

/// Holds a context's ticket as its default connection's name: empty without one.
static CARRIER: LazyLock<DatabaseManager> = LazyLock::new(|| {
    DatabaseManager::new(
        &laravel::config::database::Database {
            default: String::new(),
            connections: BTreeMap::default(),
        },
        "",
    )
});

/// The scope each ticket stands for.
static HANDED_OVER: Mutex<BTreeMap<u64, Scope>> = Mutex::new(BTreeMap::new());

/// The ticket of each stream's own task, while it runs.
static TASKS: Mutex<BTreeMap<tokio::task::Id, u64>> = Mutex::new(BTreeMap::new());

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);

fn handed_over() -> MutexGuard<'static, BTreeMap<u64, Scope>> {
    HANDED_OVER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn tasks() -> MutexGuard<'static, BTreeMap<tokio::task::Id, u64>> {
    TASKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The ticket the current context holds.
fn ticket() -> Option<u64> {
    CARRIER.default_connection_name().parse().ok()
}

/// The scope handed to this task's context, for a task with none of its own.
pub(super) fn scope() -> Option<Scope> {
    let ticket = ticket().or_else(|| tasks().get(&tokio::task::try_id()?).copied())?;
    handed_over().get(&ticket).cloned()
}

/// Run `future`, another scope's work, without the ticket: a task it starts has no tenant, as
/// anywhere else, rather than the stream's.
pub(super) async fn without<F: Future>(future: F) -> F::Output {
    let future = std::pin::pin!(future);
    if ticket().is_none() {
        return future.await;
    }
    CARRIER.using_connection("", future).await
}

/// Whether this task has no scope of its own and was handed one that has ended.
pub(super) fn ended() -> bool {
    SCOPE.try_with(|_| ()).is_err()
        && ticket().is_some_and(|ticket| !handed_over().contains_key(&ticket))
}

/// How many of the tenant `key`'s scopes are handed over.
pub(crate) fn count(key: &str) -> usize {
    handed_over()
        .values()
        .filter_map(|scope| scope.tenant.as_ref())
        .filter(|tenant| tenant.key.as_str() == key)
        .count()
}

/// A scope handed to the tasks that [`start`](Self::start) starts, for as long as this lives.
pub(crate) struct Handover {
    ticket: u64,
    scope: Scope,
    context: Context,
    span: tracing::Span,
    /// Keeps the `tenant` log label while the work runs, after the caller's scope has ended.
    label: Option<Mirror>,
}

impl Handover {
    /// The current scope, ready to hand over. `None` with no scope, or outside an application.
    pub(crate) fn of_current_scope() -> Option<Arc<Self>> {
        let context = Context::current()?;
        let current = super::scope()?;
        let label = Mirror::set(current.tenant.as_ref().map(|tenant| tenant.key.as_str()));
        let scope = Scope {
            label: label.as_ref().map(|label| label.entry),
            ..current
        };
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        handed_over().insert(ticket, scope.clone());
        Some(Arc::new(Self {
            ticket,
            scope,
            context,
            span: tracing::Span::current(),
            label,
        }))
    }

    /// Run `start`, which may start tasks with a copy of the current context: they run in the
    /// scope.
    pub(crate) fn start<R>(&self, start: impl FnOnce() -> R) -> R {
        CARRIER
            .using_connection(self.ticket.to_string(), async { start() })
            .now_or_never()
            .expect("nothing in it waits")
    }

    /// Mark the current task as the one that runs the stream, until the returned value is
    /// dropped: with the task, since IDs are only unique among running ones.
    pub(crate) fn own_task(&self) -> Option<OwnTask> {
        let task = tokio::task::try_id()?;
        tasks().insert(task, self.ticket);
        Some(OwnTask(task))
    }

    /// Run `future` in the scope.
    pub(crate) async fn enter<F: Future>(self: Arc<Self>, future: F) -> F::Output {
        let scoped = SCOPE.scope(self.scope.clone(), future);
        let scoped = tracing::Instrument::instrument(scoped, self.span.clone());
        self.context.clone().scope(scoped).await
    }

    /// Run `function` in the scope.
    pub(crate) fn enter_sync<R>(&self, function: impl FnOnce() -> R) -> R {
        self.context.clone().sync_scope(|| {
            self.span
                .in_scope(|| SCOPE.sync_scope(self.scope.clone(), function))
        })
    }
}

/// See [`Handover::own_task`].
pub(crate) struct OwnTask(tokio::task::Id);

impl Drop for OwnTask {
    fn drop(&mut self) {
        tasks().remove(&self.0);
    }
}

impl Drop for Handover {
    fn drop(&mut self) {
        // Out of the lock before it's dropped: it may hold the last lease on a connection.
        let _scope = handed_over().remove(&self.ticket);
        // The label is written to the context, and this may be dropped outside it.
        let label = self.label.take();
        self.context.clone().sync_scope(|| drop(label));
    }
}
