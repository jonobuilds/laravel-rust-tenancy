# Logs {#logs-traces-and-reported-errors}

## Introduction

When something goes wrong for one tenant, you want to know which one. Every tenant scope runs in a [`tracing`](https://docs.rs/tracing) span named **`tenant`**, with the tenant's key in its `tenant` field, so log lines, reported errors and traces from a tenant's work carry its key without you passing it around.

With a text log channel that prints spans, a line from a tenant's request reads like:

```text
WARN tenant{tenant=acme}: app: invoice 42 has no customer
```

It covers every way into a tenant scope: `tenancy::run`, the `InitializeTenancy` middleware, tenant queue jobs, `tenants:run` and `Tenants::run_each`, in both modes and on every driver.

## What carries the tenant {#what-carries-the-tenant}

Whatever runs inside the scope carries the span:

- **log lines** your code and the package write, on every log channel that prints spans;
- **errors Laravel reports** at a handler's boundary, which it logs at `error` level inside the scope, so a `tracing` layer such as Sentry's, added with `with_logging`, sees the key;
- **exported traces**: with OpenTelemetry on, each scope is a span with a `tenant` attribute;
- work in **`tenancy::spawn`** tasks and **`tenancy::stream`** bodies, which keep the span they were made in.

## Keeping a log file for each tenant {#files}

`TenantLogFiles` also writes each tenant's lines to files of its own, one a day. Add it as a log layer:

```rust
use laravel::Application;
use laravel_rust_tenancy::logs::TenantLogFiles;

let app = Application::configure()
    .with_logging(|logging, config| {
        // storage/logs/tenants/acme/laravel.2027-01-31.log
        let directory = config.app.base_path.join("storage/logs/tenants");
        logging.layer(TenantLogFiles::new(directory).days(14));
    });
```

- It writes `INFO` and above. `.level(tracing::Level::WARN)` changes that.
- `.days(14)` keeps each tenant's newest 14 files. Without it, every file is kept.
- Your configured channels still get every line, and a line logged outside every tenant's scope goes only to them.
- Each line is written before your code goes on, so use local storage. On a platform that discards local files, filter your log service on the `tenant` field instead.
- **Delete a removed tenant's directory yourself**, `storage/logs/tenants/acme`, in your [deletion handler](/features/scheduled-deletion#set-up).

## Adding the tenant to your own error reporter {#in-your-own-error-reporter}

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

A reporter registered with `report_all` runs in the task that reports, inside the scope, so it can read the key itself with `tenancy::current_key()`.

## Logging several tenants at once {#while-several-tenants-run-at-once}

`run_each_concurrent` and `tokio::join!` run several tenants' work in one task. The span belongs to each tenant's future, so **each line carries its own tenant**.

The `tenant` [context value](/guide/how-isolation-works) is different: Laravel shares one context between every task of a request or command, so it can't name every tenant at once. While the running scopes are nested in one chain, it's the innermost one's key; while two or more run side by side, and once they've all ended, it's the value from before the first started, so it never names a scope that has ended, or one tenant while another runs beside it. Use the span for anything that must be right, and never use the context value to decide what data to touch.

## Work with no tenant {#what-has-no-tenant}

- **Errors outside a tenant scope**, such as `InitializeTenancy` refusing a host it can't resolve, or a middleware failing before the scope is entered.
- **Central work started outside a tenant scope.** `tenancy::central` inside a tenant scope keeps the span: that work is done on the tenant's behalf.
- **Raw `tokio::spawn`** tasks, which start with no span and no scope. Use `tenancy::spawn`.

## Filtering logs {#filtering-logs}

The span is at `ERROR` level, target `laravel_rust_tenancy`, so a filter that keeps errors keeps it, and an error logged inside a scope is never left without its tenant. A filter that turns `laravel_rust_tenancy` off removes it.
