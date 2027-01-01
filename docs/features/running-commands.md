# Running code as a tenant {#running-commands-code-and-scheduled-tasks-for-tenants}

## Introduction

Inside a tenant request you don't need to do anything: `InitializeTenancy` runs your handler as the tenant, and `Project::for_tenant()` queries that tenant's database. This page is for the rest of your code: a console command, a scheduled task, a background task, a streamed response, or a loop over every tenant.

The package keeps the current tenant in a **tenant scope** (the tenant's key and, in database-per-tenant mode, its database connection, held together while some code runs). Code inside the scope reads and writes that tenant's data. Code outside it has no tenant, and tenant helpers there return an error rather than guess.

Most of this page is about entering the scope on purpose, and about the few places where ordinary-looking code leaves it without your noticing.

## Running code as one tenant {#running-code-as-a-tenant}

```rust
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::TenantFinder as _;
use laravel_rust_tenancy::{TenantKey, tenancy};

let key = TenantKey::parse("acme")?;
let Some(acme) = Teams.find(&key).await? else {
    return Ok(());
};

let projects = tenancy::run(&acme, async {
    // Inside Acme's scope: queries use Acme's database connection.
    Project::for_tenant()?.get().await
})
.await??;
```

`tenancy::run(&tenant, future)` runs `future` as the tenant. In database-per-tenant mode the tenant's connection is the default inside it, so plain model queries go to `tenant_acme` too. In single-database mode, tenant-scoped models and helpers see the tenant's key. The scope ends when the future finishes, panics or is dropped.

`tenancy::run` returns an error when it can't enter the scope: an invalid key, or a tenant whose database isn't ready. That's the outer `?`; the inner one is your own future's result.

To reach central data from inside a tenant scope, wrap that part in `tenancy::central(..)`. It suspends the scope and uses the central connection until its future finishes.

### Reading the current tenant {#reading-the-current-tenant}

```rust
let key = tenancy::require_key()?;            // "acme", or NoTenant outside a scope
let team = tenancy::current::<Team>()?;       // the tenant itself
let maybe = tenancy::current_key();           // Option<String>, never an error
```

Use these, and only these, to ask which tenant is running.

::: warning The `tenant` context value is a log label only.
Laravel shares one context between every task of a request, so `laravel::context::get("tenant")` can hold another task's tenant. Read the tenant with `tenancy::current_key()`, `tenancy::require_key()` or `tenancy::current::<T>()` instead.
:::

For logs and reported errors, the `tenant` [span](/features/logs-and-errors) carries the right key, even while several tenants run at once.

### Each tenant's language {#language}

```rust
use laravel::http::{Middleware, Next, Request, Response};
use laravel::lang;
use laravel_rust_tenancy::tenancy;

/// Answers in the team's own language.
pub struct SpeakTeamsLanguage;

impl Middleware for SpeakTeamsLanguage {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        lang::set_locale(tenancy::current::<Team>()?.locale.clone());
        Ok(next.run(request).await)
    }
}
```

Give tenants a language, such as a `locale` column on `teams`, and set it with a middleware after `InitializeTenancy`. The handler, its translations and the response, an error page included, are then in that language. A visitor's own choice can still win: set it later, in the same middleware or in the handler.

A tenant scope starts in the language it's entered with, and a change made inside ends with the scope. So `tenancy::run` for a team in Spanish leaves the next team, and central code, in the language they had, also when teams run at once. The package doesn't choose a language for you: for a command, a job or a loop over tenants, set it first thing inside the scope.

```rust
/// `work` as `team`, in its language.
pub async fn as_team<F: Future>(team: &Team, work: F) -> laravel::Result<F::Output> {
    tenancy::run(team, async {
        lang::set_locale(team.locale.clone());
        work.await
    })
    .await
}
```

A queued job starts in the language it was dispatched in, so a job dispatched from a request in Spanish runs in Spanish.

### Work that runs when the request ends {#finish-callbacks}

```rust
use laravel::context;

let team = tenancy::current::<Team>()?;
context::on_finish(move || async move {
    tenancy::run(&team, async {
        // As Acme again.
        Ok::<_, laravel::Error>(())
    })
    .await?
});
```

Laravel's `context::on_finish` and `on_finish_for` run their callback when the request, job or command finishes, **after** the tenant scope has ended. Without the `tenancy::run` above, the callback runs as central code: in database-per-tenant mode its queries go to the central database. Capture the tenant when you register the callback and enter it again, as above.

### Transactions around a tenant scope {#transactions-around-a-tenant-scope}

`db::in_transaction()` asks about the default connection, which inside a tenant scope is the tenant's. In database-per-tenant mode, a central transaction open around `tenancy::run` isn't the tenant's: the tenant's queries don't join it, and its rollback keeps them. In single-database mode the tenant uses the central connection, so they join it and roll back with it.

`db::observe_transaction()` and `db::after_commit` follow the innermost transaction on **any** connection, as Laravel documents. Inside a tenant scope nested in a central transaction, that's the central transaction, even in database-per-tenant mode: an `after_commit` callback registered there is dropped if the central transaction rolls back, though the tenant's own writes were kept. Open the tenant's transaction inside the scope when the callback is about the tenant's writes.

## Streamed responses {#streamed-responses}

```rust
use laravel::http::Streamed;
use laravel::stream::stream;
use laravel_rust_tenancy::tenancy;

async fn export() -> Streamed {
    Streamed::new(tenancy::stream(stream! {
        // Runs as the tenant, on its connection, on every poll.
        yield "rows".to_owned();
    }))
}
```

::: danger A streamed body runs after the tenant scope has ended.
A `Streamed`, `JsonStream`, `EventStream` or `Download::stream` body is polled after the handler and every middleware have returned, so with no tenant and on the **central** connection: a plain model query inside it reads the central database and sends those rows to the tenant's client. Wrap every streamed body that touches tenant data in `tenancy::stream(..)`, inside the handler, as above.
:::

An AI agent's streamed reply has a wrapper of its own: see [AI SDK](/features/ai#streaming).

`tenancy::stream` captures the tenant scope and the request's context, with its connection, and re-enters both around every poll. It also keeps the tenant's connection from being evicted while the body streams. A cursor started in the handler (`Model::query().cursor()`) already holds its connection, but wrapping it does no harm.

If you forget, a `for_tenant()` query in the body fails with `TenantConnectionOutsideScope` instead of reading central rows, and [rule B of the central-connection rule](/database/tenant-tables#the-central-connection-rule) refuses plain queries on declared tenant tables as a backstop.

## Spawned tasks {#spawned-tasks}

```rust
use laravel_rust_tenancy::tenancy;

let handle = tenancy::spawn(async {
    Project::for_tenant()?.get().await
});
let projects = handle.await??;
```

**Neither `tokio::spawn` nor `laravel::task::spawn` carries the tenant.** Start background work from tenant code with `tenancy::spawn`, which is `laravel::task::spawn` plus the caller's tenant scope. Like `laravel::task::spawn`, it panics outside a Laravel application context.

A `laravel::task::spawn` task keeps the tenant's connection but not the scope, so its queries on that connection are refused with `TenantConnectionOutsideScope`. A raw `tokio::spawn` task has neither.

## Inline jobs {#inline-jobs}

```rust
use laravel::queue::job;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};

#[derive(laravel::queue::Queueable)]
pub struct SendInvoice {
    tenant: JobTenant,
    invoice_id: i64,
}

#[job(name = "invoices.send", tries = 3)]
impl SendInvoice {
    fn middleware(&self) -> TenantAware<Teams> {
        TenantAware::new(&self.tenant, Teams)
    }

    async fn handle(self) -> laravel::Result<()> {
        // Runs as the dispatching tenant, on its database connection.
        Ok(())
    }
}
```

A job run inline (`dispatch_sync`, the `sync` queue connection, queued listeners, mail and notifications on `sync`) runs in a fresh framework context. That resets the connection but not the package's scope, so tenant helpers there fail with `ScopeConnectionMismatch`.

Give every tenant job `TenantAware`, which re-enters the tenant properly, inline or on a worker. [Queued jobs](/features/queued-jobs) covers the rest: dispatching, model fields and failures.

## Running code for every tenant {#running-code-for-every-tenant}

```rust
use std::num::NonZeroUsize;

use laravel::container::Inject;
use laravel_rust_tenancy::{Tenants, tenancy};

async fn prune_every_tenant(tenants: Inject<Tenants>) -> laravel::Result<()> {
    let chunk = NonZeroUsize::new(100).unwrap();
    let at_once = NonZeroUsize::new(4).unwrap();
    let results = tenants
        .run_each_concurrent(chunk, at_once, |key| async move {
            // Inside the tenant's scope: its connection is the default.
            tracing::info!("pruning {key} ({:?})", tenancy::current_key());
            Ok(())
        })
        .await?;
    for (key, error) in results.failed() {
        tracing::error!("{key}: {error}");
    }
    Ok(())
}
```

`Tenants::run_each` runs a closure as every tenant, one at a time; `Tenants::run_each_concurrent` runs up to its limit at once. Use them from a command, a job or a scheduled task. (`Tenants::each` and `Tenants::walk` hand you tenants without entering their scope; these enter it for you.)

- **Every tenant, in key order**, read `chunk` at a time. The closure gets the tenant's key and runs inside `TenantEntry::run`: in database-per-tenant mode the tenant's connection is the default; in single-database mode tenant models and helpers see the tenant.
- **One tenant's error never stops the others.** A tenant whose scope can't be entered (one that isn't ready, or whose database doesn't carry its stored identity) gets that error, and its closure doesn't run.
- **Results come back as `TenantResults`**, a `(TenantKey, Result)` for every tenant in key order, with `succeeded()`, `failed()` and `into_result()`. `into_result()` logs each failure with its tenant and returns `TenantsFailed` naming the tenants that failed.
- **An error reading tenants stops the walk**, and the call returns it (for example `NotEnumerable`, when the finder has no `chunk`). With `run_each_concurrent`, no further tenant starts, and the error is returned once the running ones finish.

`run_each_concurrent` runs its tenants **in the calling task**, not on other threads, so each tenant's scope stays its own. In database-per-tenant mode, the limit is also how many tenant databases are open at once.

### Choosing tenants in your own commands {#selection}

```rust
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use laravel_rust_tenancy::Tenants;
use laravel_rust_tenancy::selection::Selection;

/// Send each team its weekly report.
#[derive(clap::Parser)]
#[command(name = "reports:send")]
struct SendReports {
    #[command(flatten)]
    selection: Selection,
}

#[command]
impl SendReports {
    async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
        let results = self
            .selection
            .run_each_open(&tenants, |key| async move {
                // Inside the tenant's scope.
                Ok(())
            })
            .await?;
        for (key, reason) in results.skipped() {
            console.line(format!("{key}: skipped: {reason}"));
        }
        results.into_result()?;
        Ok(0)
    }
}
```

`Selection` gives a command the package's own `--tenant`, `--skip-tenant` and `--chunk` [options](/reference/console-commands#options). Register the command with your application's commands as usual, since it chooses its tenants itself.

`run_each` runs the closure as every tenant the options select. `run_each_open` leaves out tenants that can't take requests now, because their database isn't ready or they're down for [maintenance](/features/maintenance), and lists them in `skipped()`. A tenant can still go down while its closure runs.

## Running a command for every tenant {#running-a-command-for-every-tenant}

```bash
cargo run -- tenants:run digest:send                                # every tenant, in key order
cargo run -- tenants:run digest:send --tenant=acme --tenant=globex  # these tenants, in this order
cargo run -- tenants:run digest:send --skip-tenant=globex           # every tenant but this one
cargo run -- tenants:run digest:send -- --dry-run                   # the command's own arguments go after --
```

`tenants:run` runs one of your application's own console commands as each selected tenant, inside the same tenant scope a request for that tenant gets.

### Registering the commands it may run {#register-the-commands-it-may-run}

```rust
use laravel::console::{Console, clap, command};
use laravel_rust_tenancy::tenancy;
use laravel_rust_tenancy::tenant_commands::TenantCommands;

/// Send each user of the current tenant their weekly digest.
#[derive(clap::Parser)]
#[command(name = "digest:send")]
struct SendDigest {
    /// Only list who would get one.
    #[arg(long)]
    dry_run: bool,
}

#[command]
impl SendDigest {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let tenant = tenancy::require_key()?;
        console.line(format!("digests for {tenant}"));
        Ok(0)
    }
}

// In `Application::configure()`:
// .with_services(|app| {
//     app.instance(TenantCommands::new().add::<SendDigest>());
// })
```

`tenants:run` only runs commands you register with `TenantCommands`. Any other name is refused, and so are the package's own `tenants:*` commands, which choose their tenants themselves.

**Register a tenant command only with `TenantCommands`**, not with the application's commands too. Then it can't run at all without a tenant. If it's also an application command and someone runs it directly, it runs centrally, and tenant-scoped helpers such as `tenancy::require_key` fail with `NoTenant`.

### What it does {#what-it-does}

- **Tenants.** Without `--tenant`, every tenant the `Tenants` finder enumerates, in key order, `--chunk` at a time (default 100). With `--tenant` (repeat it for several), those tenants in the order given. Every key is checked before any tenant runs, so an invalid key runs nothing. A key the finder doesn't know is reported as failed, and the others still run.
- **Arguments.** Everything after `--` is the command's own arguments, parsed once against the command's definition before any tenant runs. Bad arguments exit with status 2 and run nothing.
- **One tenant at a time, in this process.** Each tenant's output follows a `key:` line.
- **Isolated commands.** A command marked `#[command(isolated)]`, or `#[command(isolatable)]` and given `-- --isolated`, takes its isolation lock in the tenant's cache segment, so each tenant runs it once at a time and a tenant whose lock is held is skipped with Laravel's "already running" line and the command's isolated exit code. Run centrally, the lock is central. It needs a [`TenantStore`](/features/cache#tenantstore) as the default store, as locks always do.
- **Failures.** A tenant fails when its scope can't be entered (a tenant that isn't ready, or whose database doesn't carry its stored identity: the command doesn't run for it), when the command returns an error, or when it exits with a non-zero status. `tenants:run` carries on with the next tenant, unless `--stop-on-failure` is given. It then prints a summary, such as ``Ran `digest:send` for 8 tenants, 1 failed. Failed: globex``, and exits with status 1 if any tenant failed.

It runs only commands written in Rust and registered with `TenantCommands`, one tenant after another: see [its limits](#limits). Laravel's `auth:prune-tokens` needs no registering: see [Pruning expired tokens](/features/authentication#pruning-tokens).

## Scheduled tasks for tenants {#scheduled-tasks-for-tenants}

```rust
use std::num::NonZeroUsize;

use laravel::container::Inject;
use laravel_rust_tenancy::Tenants;

// In `Application::configure()`:
// .with_schedule(|schedule, _config| {
//     // A registered tenant command, through tenants:run:
//     schedule.command("tenants:run digest:send").weekly();
//
//     // Or a callback, four tenants at a time:
//     schedule
//         .call(|tenants: Inject<Tenants>| async move {
//             tenants
//                 .run_each_concurrent(
//                     NonZeroUsize::new(100).unwrap(),
//                     NonZeroUsize::new(4).unwrap(),
//                     |_key| prune_old_rows(),
//                 )
//                 .await?
//                 .into_result()
//         })
//         .name("prune every tenant")
//         .daily()
//         .on_one_runner();
// })
```

The framework's scheduler runs tasks centrally. To run one for every tenant, schedule `tenants:run` with a registered tenant command, or a callback that calls `run_each_concurrent`, as above. Each tenant's work runs in its scope, exactly as in the sections above.

- **A failing tenant fails the task, and the others still run.** `tenants:run` exits with 1, and `into_result()` returns `TenantsFailed` after logging each tenant's error, so `schedule:run` reports the task as failed and exits with 1. Without `into_result()`, a callback that returns `Ok(())` hides tenants' failures.
- **It's one task for all tenants, not one per tenant.** Overlap and single-runner locks (`without_overlapping`, `on_one_runner`) apply to the whole task. The scheduler's own locks live in the default cache store; with the package's `TenantStore` they're stored under the central segment, because the scheduler runs centrally.

## Tenant keys {#tenant-keys}

A tenant key must match `[a-z0-9_-]{1,64}`: 1 to 64 lowercase ASCII letters, digits, `_` or `-`. **An uppercase key such as `Acme` is rejected, never folded to lowercase**, so two tenants can't meet on a case-insensitive database, collation or file system. A [reserved key](/database/creating-and-removing-tenants#reserved-keys), such as `www`, is refused too.

`TenantKey::parse` checks a key, and every key the package uses passes through it. The package builds connection names, database names, cache keys and SQL literals only from validated keys.

Hosts are compared in one normalised form, lowercase with no port or trailing dot: see [Matching hosts](/features/resolvers-and-middleware#matching-hosts).

## When tenant code is refused {#the-scope-check}

Every tenant-scoped helper (`require_key`, `current`, `for_tenant`, `TenantRef::load`, `TenantStore`, `TenantCache`, `JobTenant`) checks the scope before it runs, and in database-per-tenant mode every query is checked again as it executes. Code that has lost its tenant, or half of it, gets one of these errors instead of reading the wrong database:

| Error | What happened | The usual fix |
|---|---|---|
| `NoTenant` | No tenant in scope | Run the code inside `tenancy::run`, or a tenant route |
| `ScopeConnectionMismatch` | A tenant is in scope, but the default connection isn't its connection | An [inline job](#inline-jobs): give it `TenantAware` |
| `TenantConnectionWithoutTenant` | A tenant's connection is active, but no tenant is in scope | Usually a task started with `laravel::task::spawn`: start it with [`tenancy::spawn`](#spawned-tasks) |
| `TenantConnectionOutsideScope` | A query on a tenant's connection ran outside that tenant's scope | A [streamed body](#streamed-responses) or [spawned task](#spawned-tasks): wrap it |

The key without its connection is the dangerous half-state: the scope says `acme` while queries would go to the central database. These checks turn it into an error. `for_tenant()` also pins its query to the tenant's connection, so a `for_tenant()` query awaited after its scope (in an unwrapped stream, say) fails instead of reading the central database. [How isolation works](/guide/how-isolation-works) explains how the checks are built.

## Under the hood

### Limits of `tenants:run` {#limits}

- **Tenants run one after another.** The framework's console is one terminal, and it doesn't let a package run a command with its output captured, so there is no concurrent mode. For concurrent work across tenants in your own code, use [`Tenants::run_each_concurrent`](#running-code-for-every-tenant).
- **Only commands written in Rust and registered with `TenantCommands`.** It can't run an arbitrary command line or another program for a tenant.
- **No ticks.** A command marked `with_ticks` runs without the application's ticks: they're started once per application, never from inside a tenant's scope.
- **Skipped tenants.** A tenant whose isolation lock is held is listed in the summary as skipped, not counted as run. With `allow_shared_default_cache` and a default store that isn't a `TenantStore`, every tenant shares the lock, and `tenants:run` warns before it starts.
- **All three drivers and both modes.** Tested on PostgreSQL, MySQL and SQLite, in database-per-tenant and single-database mode.

### Running tenants at once

While several tenants run at once in `run_each_concurrent`, the `tenant` log context value names none of them, and goes back to what it was once they've all finished: it's a log label only. The `tenant` [span](/features/logs-and-errors) is each tenant's own, so log lines and reported errors carry the right key.

`run_each`, `run_each_concurrent` and scheduled tasks are tested on PostgreSQL, MySQL and SQLite, in database-per-tenant and single-database mode; scheduled tasks with `schedule:run`.

### The language {#the-language}

Laravel keeps the language on its shared context. A scope runs in a copy of the context that differs only in where `set_locale` writes, so there's nothing to put back when the scope ends, fails or is dropped.

A request is the exception. What runs after the tenant's scope belongs to the same response: outer middleware, the error page and a streamed body. So the tenancy middleware hands the language the handler ended in back to the request. In a job, it isn't handed back: job middleware outside `TenantAware`, a `failed` hook and the next job in a chain keep the language the job was dispatched in. Tests: `tests/locale.rs`.

### The scope

The scope belongs to the package, not to Laravel's shared request context, so two tenants run concurrently in one request can't overwrite each other. That's also why the `tenant` context value can't be trusted: Laravel's context is the shared one.

The framework can reset the default connection without the package knowing, for example when it runs a job inline in a fresh context. That's the case `ScopeConnectionMismatch` catches. The query-time check hooks the framework's `before_executing`, which sees every builder and raw query just before it runs, with the connection it's about to use.
