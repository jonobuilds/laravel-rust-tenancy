# Running commands, code and scheduled tasks for tenants

`tenants:run` runs one of your application's own console commands as each selected tenant, inside the same tenant scope a request for that tenant gets: in database-per-tenant mode the tenant's connection is the default, and in single-database mode tenant-scoped models and helpers see the tenant's key.

```bash
cargo run -- tenants:run digest:send                                # every tenant, in key order
cargo run -- tenants:run digest:send --tenant=acme --tenant=globex  # these tenants, in this order
cargo run -- tenants:run digest:send -- --dry-run                   # the command's own arguments go after --
```

## Register the commands it may run

`tenants:run` only runs commands you register with `TenantCommands`. Any other name is refused, and so are the package's own `tenants:*` commands, which choose their tenants themselves.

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

**Register a tenant command only with `TenantCommands`**, not with the application's commands too. Then it can't run at all without a tenant. If it is also an application command and someone runs it directly, it runs centrally, and tenant-scoped helpers such as `tenancy::require_key` fail with `NoTenant`.

## What it does

- **Tenants.** Without `--tenant`, every tenant the `Tenants` finder enumerates, in key order, `--chunk` at a time (default 100). With `--tenant` (repeat it for several), those tenants in the order given. Every key is checked before any tenant runs: an invalid key runs nothing. A key the finder doesn't know is reported as failed and the others still run.
- **Arguments.** Everything after `--` is the command's own arguments, parsed once against the command's definition before any tenant runs. Bad arguments exit with status 2 and run nothing.
- **One tenant at a time, in this process.** Each tenant's output follows a `key:` line.
- **Failures.** A tenant fails when its scope can't be entered (a tenant that isn't ready, or whose database doesn't carry its stored identity: the command doesn't run for it), when the command returns an error, or when it exits with a non-zero status. `tenants:run` carries on with the next tenant, unless `--stop-on-failure` is given, then prints a summary, `Ran `digest:send` for 8 tenants, 1 failed. Failed: globex`, and exits with status 1 if any tenant failed.

## Limits

- **Tenants run one after another.** The framework's console is one terminal, and it doesn't let a package run a command with its output captured, so there is no concurrent mode. For concurrent work across tenants in your own code, use [`Tenants::run_each_concurrent`](#running-code-for-every-tenant).
- **Only commands written in Rust and registered with `TenantCommands`.** It can't run an arbitrary command line or another program for a tenant.
- **All three drivers and both modes.** Tested on PostgreSQL, MySQL and SQLite, in database-per-tenant and single-database mode.

## Running code for every tenant

`Tenants::run_each` and `Tenants::run_each_concurrent` run a closure inside each tenant's scope, from a command, a job or a scheduled task. `Tenants::each` and `Tenants::walk` hand you tenants without entering their scope; these enter it for you.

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

- **Every tenant, in key order**, read `chunk` at a time. The closure gets the tenant's key and runs inside `TenantEntry::run`: in database-per-tenant mode the tenant's connection is the default; in single-database mode tenant models and helpers see the tenant.
- **Results**: `TenantResults`, a `(TenantKey, Result)` for every tenant in key order, with `succeeded()`, `failed()` and `into_result()`, which logs each failure with its tenant and returns `TenantsFailed` naming the tenants that failed. A tenant whose scope can't be entered (one that isn't ready, or whose database doesn't carry its stored identity) gets that error and its closure doesn't run. One tenant's error never stops the others.
- **Errors reading tenants** stop the walk: the call returns the error (for example `NotEnumerable`, when the finder has no `chunk`). With `run_each_concurrent`, no further tenant starts, and the error is returned once the running ones finish.
- **`run_each_concurrent` runs up to its limit at once, in the calling task**, not on other threads, so each tenant's scope stays its own. In database-per-tenant mode, the limit is also how many tenant databases are open at once. While several tenants run, the `tenant` log context value shows whichever scope wrote it last: it's a log label only. The `tenant` [span](/features/logs-and-errors) is each tenant's own, so log lines and reported errors carry the right key.
- **All three drivers and both modes.** Tested on PostgreSQL, MySQL and SQLite, in database-per-tenant and single-database mode.

## Scheduled tasks for tenants

The framework's scheduler runs tasks centrally. Two ways to run one for every tenant:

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

- **Each tenant's work runs in its scope**, exactly as `tenants:run` and `run_each_concurrent` do above: its own database in database-per-tenant mode, its key in single-database mode.
- **A failing tenant fails the task, and the others still run.** `tenants:run` exits with 1, and `into_result()` returns `TenantsFailed` after logging each tenant's error, so `schedule:run` reports the task as failed and exits with 1. Without `into_result()`, a callback that returns `Ok(())` hides tenants' failures.
- **One task for all tenants, not one per tenant.** Overlap and single-runner locks (`without_overlapping`, `on_one_runner`) apply to the whole task. The scheduler's own locks live in the default cache store; with the package's `TenantStore` they're stored under the central segment, because the scheduler runs centrally.
- Tested on PostgreSQL, MySQL and SQLite, with `schedule:run`.
