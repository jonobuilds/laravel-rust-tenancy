# Cache, locks and rate limits {#cache-locks-and-rate-limits}

## Introduction

The package gives each tenant its own share of the cache: its own keys, its own locks and its own rate-limit counters. Make `TenantStore` your default store, and Laravel's cache, atomic locks, rate limiter, HTTP `Throttle` and password resets all work per tenant, with no change to your code.

You need it because Laravel's cache prefix is fixed when the application is configured, and its locks, rate limiter and password-reset tokens use plain keys. In database-per-tenant mode, user IDs repeat across tenants, so `acme`'s user 1 and `globex`'s user 1 would share a password-reset entry, a lock or a rate limit.

## Making the default store per tenant {#tenantstore}

```rust
// src/app.rs
use laravel::config::cache::StoreConfig;

// In Application::configure():
.with_config(|config, _env| {
    config.cache.add_store(
        "tenant",
        StoreConfig::custom(laravel_rust_tenancy::cache::MEMORY_DRIVER),
    );
    config.cache.default = "tenant".into();
})
```

This is the `tenancy-memory` driver: a `TenantStore` over Laravel's in-memory store. `TenantStore` puts every key, lock name and rate-limit key under `tenant:{key}:` inside a tenant, and under `central:` outside one. It does so **inside the store**, so the framework's own features are isolated too: password resets, `laravel::cache::lock`, `laravel::rate_limit` and HTTP `Throttle`.

Inside a tenant, `flush` is refused (`TenantFlush`), because it would remove every tenant's entries. Flush from central code.

The in-memory store suits tests and a single development server. Its entries are lost on a restart, and each server has its own, so a password reset link emailed before a deploy, or opened on another server, fails. In production, use the database or Redis store below. `tenancy:install` sets one up, and keeps the in-memory store for `APP_ENV=testing`.

## Using the database {#using-the-database}

The `tenancy-database` driver is a `TenantStore` over the framework's `cache` and `cache_locks` tables, always on the central connection, even inside a tenant's scope where the default connection is the tenant's. Entries are rows, so they survive a restart and every server reading the central database shares them. It needs no extra feature:

```rust
// src/app.rs
use laravel::config::cache::StoreConfig;
use laravel_rust_tenancy::cache::DATABASE_DRIVER;

// In Application::configure():
.with_config(|config, _env| {
    config.cache.add_store("tenant", StoreConfig::custom(DATABASE_DRIVER));
    config.cache.default = "tenant".into();
})
```

The tables are the framework's: a central migration containing `laravel::cache::tables!();` creates them, as Laravel's starter kits already do. `tenancy:install` writes one when your migrations have none. `DatabaseStoreSettings` names another connection or other tables: see [Configuration](/reference/configuration#databasestoresettings). Expired rows stay until they're read or pruned, as with the framework's database store.

## Using Redis {#using-redis}

With the package's `redis` feature, the `tenancy-redis` driver is a `TenantStore` over the package's own Redis store, on the framework's Redis connections:

```rust
// src/app.rs
use laravel::config::cache::StoreConfig;
use laravel_rust_tenancy::cache::{REDIS_DRIVER, RedisStoreSettings};

// In Application::configure():
.with_config(|config, _env| {
    config.cache.add_store(
        "tenant",
        StoreConfig::custom(REDIS_DRIVER).settings(RedisStoreSettings {
            prefix: "example_tenancy:".into(),
            ..RedisStoreSettings::default()
        }),
    );
    config.cache.default = "tenant".into();
})
```

Every key starts with the store's prefix: the application's cache prefix, unless `prefix` says otherwise. A central `flush` deletes only keys with that prefix, never the whole Redis database. [Configuration](/reference/configuration#redisstoresettings) lists the other settings.

## When the application refuses to boot {#when-the-application-refuses-to-boot}

In database-per-tenant mode the default store must keep tenants apart, or the application refuses to boot with `SharedDefaultCacheStore`. These stores pass:

- a `tenancy-memory`, `tenancy-database` or `tenancy-redis` store;
- `discard`;
- a failover whose stores all pass;
- a store whose driver you've listed in `tenant_cache_drivers`, for a driver of your own that returns a `TenantStore` (below).

Set `allow_shared_default_cache = true` only if nothing tenant-specific uses the default store. Both settings are in [Configuration](/reference/configuration#tenancyconfig).

## Wrapping a store of your own {#wrapping-a-store-of-your-own}

Register a driver that returns `TenantStore::new(your_store)`, and list it in `tenant_cache_drivers`:

```rust
// src/app.rs
use laravel::config::cache::StoreConfig;
use laravel_rust_tenancy::TenancyConfig;
use laravel_rust_tenancy::cache::TenantStore;

// In Application::configure():
.with_services(|app| {
    app.cache().extend("tenant-custom", |_app, _definition| async {
        Ok(TenantStore::new(MyStore::default()))
    });
})
.with_config(|config, _env| {
    config.cache.add_store("tenant", StoreConfig::custom("tenant-custom"));
    config.cache.default = "tenant".into();

    let tenancy = config.section_mut::<TenancyConfig>();
    tenancy.tenant_cache_drivers = vec!["tenant-custom".into()];
})
```

Laravel Rust doesn't let a package wrap its built-in `database` or `redis` store (see [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 3). That's why `tenancy-database` and `tenancy-redis` are stores of their own. For the built-in stores, use `TenantCache`.

## Caching for the current tenant in any store {#tenantcache}

`TenantCache` is a thin, explicit wrapper for any store, including the built-in ones `TenantStore` can't wrap:

```rust
use laravel::rate_limit::Limit;
use laravel::time::ToSpan;
use laravel_rust_tenancy::cache::TenantCache;

// Inside a tenant scope, such as a tenant route's handler:
let cache = TenantCache::store("redis")?;
cache.put("report", &report, 10.minutes()).await?;   // stores `tenant:acme:report`

let lock = cache.lock("import", 30.seconds())?;       // lock `tenant:acme:import`

if TenantCache::attempt("exports", Limit::per_minute(5)).await?.is_err() {
    // Too many exports this minute, for this tenant.
}
```

It prefixes keys, locks and rate-limit keys as `TenantStore` does, but **fails with `NoTenant`** outside a tenant, instead of using the central segment. `TenantCache::default_store()` wraps the default store.

## Under the hood

### Segments {#segments}

Tenant keys can't contain `:`, so `tenant:{key}:` segments can't collide with each other or with `central:`. The segment is read from the package's own scope through `tenancy::checked_key()`, so a cache call where the scope and the active connection disagree fails instead of using the central segment; see [How isolation works](/guide/how-isolation-works#essentials).

### Tests {#tests}

Tests cover each framework feature through a `TenantStore` default store: `f6_framework_cache_entries_are_not_visible_across_tenants` (password-reset entries), `f6_two_tenants_hold_the_same_named_framework_lock`, `f6_the_rate_limiter_counts_per_tenant`, `f6_http_throttle_counts_per_tenant` and `f6_a_tenant_cannot_flush_the_shared_store`, in `tests/review.rs`; and `sound_tenant_store_segments_cannot_collide_or_share_locks` in `tests/review2.rs`. `tests/database_cache.rs` runs the same features through `tenancy-database` on each driver, and checks that a tenant's entry is a row in the central `cache` table.
