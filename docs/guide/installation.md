# Installation

## Requirements

- Rust 1.99 or newer
- `laravel-rust` `=0.1.4` (see [Version pairing](/reference/version-pairing))
- PostgreSQL

## Add the package and its provider

```toml
[dependencies]
laravel = { package = "laravel-rust", version = "=0.1.4", default-features = false, features = ["database-postgres"] }
laravel-rust-tenancy = "0.1.0-beta.2"
```

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(TenancyServiceProvider);
    })
```

Each release of `laravel-rust-tenancy` supports exactly one `laravel-rust` version. **Upgrade the two together.** See [Version pairing](/reference/version-pairing).

## Features

| Feature | Default | What it adds |
|---|---|---|
| `postgres` | Yes | PostgreSQL support: `PostgresDatabaseManager`, the tenant migrator and its advisory lock |
| `redis` | No | The `tenancy-redis` cache driver: a tenant-segmented Redis store. See [Cache, locks and rate limits](/features/cache) |
| `testing` | No | Test helpers for applications: `testing::as_tenant` and `testing::with_tenant_database`. Enable it in dev-dependencies only. See [Testing](/features/testing) |

```toml
[dev-dependencies]
laravel-rust-tenancy = { version = "0.1.0-beta.2", features = ["testing"] }
```

Next: the [Quick start](./quick-start).
