# Logs, traces and reported errors

Every tenant scope runs in a [`tracing`](https://docs.rs/tracing) span named **`tenant`**, with the tenant's key in its `tenant` field. Whatever runs inside the scope carries it:

- **log lines** your code and the package write, on every log channel that prints spans;
- **errors Laravel reports** at a handler's boundary, which it logs at `error` level inside the scope, so a `tracing` layer such as Sentry's, added with `with_logging`, sees the key;
- **exported traces**: with OpenTelemetry on, each scope is a span with a `tenant` attribute;
- work in **`tenancy::spawn`** tasks and **`tenancy::stream`** bodies, which keep the span they were made in.

It covers every way into a tenant scope: `tenancy::run`, the `InitializeTenancy` middleware, tenant queue jobs, `tenants:run` and `Tenants::run_each`, in both modes and on every driver.

With a text log channel that prints spans, a line from a tenant's request reads like:

```text
WARN tenant{tenant=acme}: app: invoice 42 has no customer
```

## While several tenants run at once

`run_each_concurrent` and `tokio::join!` run several tenants' work in one task. The span belongs to each tenant's future, so **each line carries its own tenant**. The `tenant` [context value](/guide/how-isolation-works) is different: Laravel shares one context between every task of a request or command, so it shows whichever scope wrote it last. Use the span for anything that must be right, and never the context value for deciding what data to touch.

## In your own error reporter

A reporter registered with `report_all` runs in the task that reports, inside the scope, so it can read the key itself:

```rust
use laravel::Application;
use laravel_rust_tenancy::tenancy;

let app = Application::configure()
    .with_errors(|errors, _config| {
        errors.report_all(|error| {
            let tenant = tenancy::current_key().unwrap_or_else(|| "central".into());
            eprintln!("[{tenant}] {error}");
        });
    });
```

## What has no tenant

- **Errors outside a tenant scope**, such as `InitializeTenancy` refusing a host it can't resolve, or a middleware failing before the scope is entered.
- **Central work started outside a tenant scope.** `tenancy::central` inside a tenant scope keeps the span: that work is done on the tenant's behalf.
- **Raw `tokio::spawn`** tasks, which start with no span and no scope. Use `tenancy::spawn`.

The span is at `ERROR` level, target `laravel_rust_tenancy`, so a filter that keeps errors keeps it, and an error logged inside a scope is never left without its tenant. A filter that turns `laravel_rust_tenancy` off removes it.
