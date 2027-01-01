# Pinning central drivers

## Introduction

Inside a tenant scope, the tenant's connection is the default connection. Every framework driver that uses "the default connection" would follow it: database sessions, cache stores, queues, failed jobs, job batches, feature flags and workflows. A tenant request would then write its session row and its dispatched jobs into the tenant's database, where the worker on the central connection never sees them.

So in database-per-tenant mode, the application **refuses to boot** until each database-backed driver names a connection of its own, normally the central one.

## Pinning the drivers {#setting-them}

Name the central connection in `.env`. In the example app it's `postgres`, the connection `DATABASE_URL` defines:

```dotenv
DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
SESSION_CONNECTION=postgres
```

Job batches have no environment variable, so set them in your application's config:

```rust
.with_config(|config, _env| {
    let central = config.database.default.clone();
    config.queue.batches.connection = Some(central);
})
```

## What each setting pins

| Subsystem | Config to pin it |
|---|---|
| Sessions (database driver) | `SESSION_CONNECTION` / `session.connection` |
| Cache (database store) | `DB_CACHE_CONNECTION` |
| Queue (database driver) | `DB_QUEUE_CONNECTION` |
| Failed jobs | `DB_QUEUE_FAILED_CONNECTION` |
| Job batches | `queue.batches.connection` in config |
| Feature flags (database store) | `DB_FEATURE_CONNECTION` |
| Workflows (database store) | `DB_WORKFLOW_CONNECTION` |

These connections are `None` by default, which means "use the default connection".

## When the application won't boot

Sessions are the one driver you can keep with the tenant instead: see [Keeping sessions in the tenant's database](/features/sessions#sessions-in-the-tenant-database).

The boot error, `CentralConnectionsUnset`, lists every missing setting at once, such as `SESSION_CONNECTION`, `DB_CACHE_CONNECTION`, `DB_QUEUE_CONNECTION`, `DB_QUEUE_FAILED_CONNECTION`, `DB_FEATURE_CONNECTION`, `DB_WORKFLOW_CONNECTION` and `queue.batches.connection`. Add each one it names, and boot again.

The default cache store has a boot check of its own: it must keep tenants apart. See [Cache, locks and rate limits](/features/cache).
