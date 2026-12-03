# Running commands for tenants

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

- **Tenants run one after another.** The framework's console is one terminal, and it doesn't let a package run a command with its output captured, so there is no concurrent mode.
- **Only commands written in Rust and registered with `TenantCommands`.** It can't run an arbitrary command line or another program for a tenant.
- **All three drivers and both modes.** Tested on PostgreSQL, MySQL and SQLite, in database-per-tenant and single-database mode.
