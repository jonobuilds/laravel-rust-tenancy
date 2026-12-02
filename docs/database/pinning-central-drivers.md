# Pinning central drivers

Inside a tenant scope, every framework driver that uses the *default* connection would follow the tenant. That includes database sessions, cache stores, queues, failed jobs, job batches, feature flags and workflows. Without pinning, sessions and queued jobs would be written into tenant databases. In database-per-tenant mode the application **refuses to boot** until each database-backed driver has an explicit connection. The boot error lists every missing setting, for example `SESSION_CONNECTION`, `DB_CACHE_CONNECTION`, `DB_QUEUE_CONNECTION`, `DB_QUEUE_FAILED_CONNECTION`, `DB_FEATURE_CONNECTION`, `DB_WORKFLOW_CONNECTION`, and `queue.batches.connection` in config.

| Subsystem | Config to pin it |
|---|---|
| Sessions (database driver) | `SESSION_CONNECTION` / `session.connection` |
| Cache (database store) | `DB_CACHE_CONNECTION` |
| Queue (database driver) | `DB_QUEUE_CONNECTION` |
| Failed jobs | `DB_QUEUE_FAILED_CONNECTION` |
| Job batches | `queue.batches.connection` in config |
| Feature flags (database store) | `DB_FEATURE_CONNECTION` |
| Workflows (database store) | `DB_WORKFLOW_CONNECTION` |

These connections are `None` by default, which means "use the default connection". Without a fix, a tenant request in database-per-tenant mode writes its session row and dispatched jobs to the **tenant** database, and the worker on the central connection never sees those jobs.

## Setting them

Job batches have no environment variable, so set them in config:

```rust
config.queue.batches.connection = Some(central.clone());    // the rest via .env, below
```

The rest go in `.env`, naming the central connection:

```dotenv
DB_CACHE_CONNECTION=postgres
DB_QUEUE_CONNECTION=postgres
DB_QUEUE_FAILED_CONNECTION=postgres
DB_FEATURE_CONNECTION=postgres
DB_WORKFLOW_CONNECTION=postgres
SESSION_CONNECTION=postgres
```

The default cache store has its own boot check: it must keep tenants apart. See [Cache, locks and rate limits](/features/cache).
