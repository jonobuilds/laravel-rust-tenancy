# Cache, locks and rate limits

Laravel's cache prefix is fixed at configuration time, and its locks, rate limiter and password-reset tokens use plain keys. In database-per-tenant mode, user IDs repeat across tenants, so those keys collide.

**In database-per-tenant mode the default store must keep tenants apart, or the app refuses to boot** (`SharedDefaultCacheStore`). A `tenancy-memory` or `tenancy-redis` store, `discard`, or a failover whose stores all qualify passes. List a driver of your own that returns a `TenantStore` in `tenant_cache_drivers`. Set `allow_shared_default_cache = true` only if nothing tenant-specific uses the default store.

## `TenantStore`

**Make `TenantStore` the default store.** It puts every key, lock name and rate-limit key under `tenant:{key}:` (or `central:` outside a tenant) **inside the store**, so the framework's own features are isolated too: password resets, `laravel::cache::lock`, `laravel::rate_limit` and HTTP `Throttle`. Tests cover all four. Inside a tenant, `flush` is refused.

```rust
.with_config(|config, _env| {
    config.cache.add_store("tenant", StoreConfig::custom(TenantStore::<MemoryStore>::MEMORY_DRIVER));
    config.cache.default = "tenant".into();
})
```

The package registers two drivers:

- **`tenancy-memory`:** `TenantStore` over the in-memory store.
- **`tenancy-redis`** (the `redis` feature): `TenantStore` over the package's own Redis store, on the framework's Redis connections. Every key starts with the store's prefix (the application's cache prefix unless `RedisStoreSettings::prefix` says otherwise), and a central `flush` deletes only keys with that prefix, never the whole Redis database.

```rust
config.cache.add_store("tenant", StoreConfig::custom(cache::REDIS_DRIVER).settings(RedisStoreSettings {
    prefix: "my_app_tenancy:".into(),
    ..RedisStoreSettings::default()
}));
config.cache.default = "tenant".into();
```

To wrap a store of your own, register a driver that returns `TenantStore::new(your_store)` and list it in `tenant_cache_drivers`. **Laravel Rust 0.1.5 doesn't let a package wrap its built-in `database` or `redis` store** (see [`UPSTREAM_ISSUE.md`](https://github.com/jonobuilds/laravel-rust-tenancy/blob/main/UPSTREAM_ISSUE.md), issue 3), which is why `tenancy-redis` is a store of its own.

## `TenantCache`

**`TenantCache`** is a thin explicit wrapper for any store, including the built-in ones `TenantStore` can't wrap. It prefixes keys, locks and rate-limit keys the same way, but **fails with `NoTenant`** outside a tenant instead of using the central segment:

```rust
let cache = TenantCache::store("redis")?;
cache.put("report", &report, 10.minutes()).await?;
let lock = cache.lock("import", 30.seconds())?;
TenantCache::attempt("exports", Limit::per_minute(5)).await?;
```
