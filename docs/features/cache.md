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

The tables are the framework's: a central migration containing `laravel::cache::tables!();` creates them, as Laravel's starter kits already do. `tenancy:install` writes one when your migrations have none. `DatabaseStoreSettings` names another connection or other tables: see [Configuration](/reference/configuration#databasestoresettings). The connection must be a central one, configured in `config.database.connections`: the store refuses a tenant's connection or the tenant template. Expired rows stay until they're read or pruned. Unlike the framework's database store, this one doesn't prune itself in the background, so schedule Laravel's `cache:prune`, which removes every tenant's expired values and locks:

```rust
// In `with_schedule`:
schedule.command("cache:prune").hourly().on_one_runner();
```

Keys are up to 255 characters, the length of the tables' `key` columns, counted with the tenant's segment and the cache prefix (`tenant:acme:laravel_cache_…`). A longer key or lock name is stored as a SHA-256 hash of all of it, tenant's segment included, as Laravel's own store does. Two long keys never meet, whichever tenants they're from. If you read the `cache` table yourself, look for `sha256:…`.

### Keys on MySQL {#keys-on-mysql}

On MySQL, keys compare by the `cache` table's collation, which ignores case and accents: within one tenant, `Report` and `report` are the same key, and so are `café` and `cafe`. On a `PAD SPACE` collation, such as `utf8mb4_unicode_ci`, trailing spaces are ignored too. The framework's own database store behaves the same, on the same tables. Tenants stay apart: the comparison never crosses a tenant's segment.

The store can't compare bytes instead, because the table's primary key holds one row per key as the collation sees it: writing `report` updates the row for `Report`. To make keys exact, give the key columns a binary collation in a central migration of your own:

```sql
ALTER TABLE cache MODIFY `key` varchar(255) COLLATE utf8mb4_bin NOT NULL;
ALTER TABLE cache_locks MODIFY `key` varchar(255) COLLATE utf8mb4_bin NOT NULL;
```

PostgreSQL and SQLite compare keys exactly.

## Direct Redis commands {#direct-redis}

The stores on this page cover Laravel's cache, locks and rate limits. A command you send to Redis yourself has one key for every tenant. With the `redis` feature, name it with `redis::key`:

```rust
use laravel_rust_tenancy::redis;

// Inside acme's scope: tenant:acme:redis:visits
laravel::redis::incr(redis::key("visits")?, 1).await?;
```

Use it for channels as well, and for patterns: `redis::key("orders:*")` matches the current tenant's keys only. Outside a tenant it fails with `NoTenant`. When you remove a tenant, `redis::forget_all(&connection, &key)` deletes the keys it named. The framework has no hook for the package to check direct commands, so a key you write by hand is shared.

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

In either mode the default store must keep tenants apart, or the application refuses to boot with `SharedDefaultCacheStore`. A shared default store would let tenants share login throttling (a successful login on one tenant resets another's count), isolated commands' locks, password-reset entries and rate limits. These stores pass:

- a `tenancy-memory`, `tenancy-database` or `tenancy-redis` store;
- `discard`;
- a failover whose stores all pass;
- a store whose driver you've listed in `tenant_cache_drivers`, for a driver of your own that returns a `TenantStore` (below).

Set `allow_shared_default_cache = true` only if nothing tenant-specific uses the default store. The application then boots and logs a warning, and `tenants:run` warns before an isolated command. Both settings are in [Configuration](/reference/configuration#tenancyconfig).

## Throttling logins {#throttling-logins}

Laravel allows five login attempts a minute for each login and client network, in `auth.attempt(..)` and `auth.validate(..)` alike, and answers `429` after that. You don't have to call anything. `.throttle(limit)` changes the limit. The counts are in the default store, so with a `TenantStore` each tenant has its own.

Two-factor codes are limited in the same way, by user. Password confirmation isn't limited by Laravel: put a `Throttle` on its route, as Laravel's guide does. If you counted login attempts yourself with `rate_limit`, remove that code.

::: danger With `allow_shared_default_cache`, login throttling is shared by every tenant.
The same email on two tenants shares one count: failures on `acme` lock the address out of `globex`, and a successful login on `globex` clears `acme`'s count, so an attacker who has an account on any tenant can reset the throttle on another tenant's account. In database-per-tenant mode, attempts at a two-factor code are shared by the users with the same ID too. Without the opt-out the application refuses to boot with a shared default store, in either mode.
:::

Laravel counts every address of an IPv6 `/64` network as one client, here and in HTTP `Throttle`, since one customer usually has a whole network. Each tenant still has its own count. If you build a rate-limit key from the client's address yourself, use `request.ip_network()`, not `request.ip()`:

```rust
let key = format!("exports:{}", request.ip_network());
```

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

### Locks released outside the scope {#locks-released-outside-the-scope}

Some locks taken inside a tenant are released where the package's scope isn't:

- `Lock::get` releases its lock even when its caller stops waiting, such as a request that times out. The framework does that release in a background task, which doesn't carry the package's scope.
- A [unique job](/features/queued-jobs#unique-jobs)'s lock is taken when the job is dispatched, and released on the worker, another process, after the job finishes or fails for good, outside every job middleware.

So when a lock is taken inside a tenant, `TenantStore` records which tenant took it, for the lock's random owner token and its name, in the wrapped store itself: a lock named `lock-owner:{hash}`, a SHA-256 of the owner and the name, whose owner is the tenant's key, beside the lock, lasting a minute longer than it. A release or refresh with that owner from outside any scope, in this process or another, reads the record and frees exactly that tenant's lock. Only `TenantStore` writes records, from inside the tenant: every key and lock name it writes for your code starts with `tenant:` or `central:`.

- A release from another tenant's scope uses that tenant's segment, so it can't free the lock, even with the owner token.
- One owner can't hold the same lock in two tenants, or in a tenant and centrally: the second take fails with `LockOwnerInAnotherTenant`, and the first tenant's record stays. See [When you see `LockOwnerInAnotherTenant`](#when-you-see-lockownerinanothertenant).
- A failed acquire keeps its record, since the store may have taken the lock before the error. A record of a lock its owner doesn't hold frees nothing.

Records live where locks live (the `cache_locks` table for `tenancy-database`, the lock connection for `tenancy-redis`), so a `cache:clear` that keeps locks keeps them too. Each take of a lock inside a tenant reads the lock first: one another owner holds is refused there, with nothing written, so a contended `block` only reads. Otherwise the take writes its record before the lock, and the release deletes it. A record whose lock expires without a release, such as a `unique_for` lock or one whose holder crashed, expires a minute later; on `tenancy-database`, its row stays until `cache:prune` removes it, as an expired lock's does.

### When the database connection is lost {#lost-connections}

Laravel sends a statement again after a lost connection, and the first may have run with only its reply lost. The `tenancy-database` store takes a lock, adds a value (`add`) and counts (`increment`, `decrement`) so that a repeat can't change the answer: a lock you got is reported as yours, and nothing is counted twice. A second acquire by the same owner still fails, as it should.

Counting can fail with the lost connection's error, when the connection drops at the very end. The count may or may not have been stored, and another process may have counted to the same value since, so the store doesn't guess. `add` does the same for a value kept for ever (`Duration::MAX`), and when expirations are kept in less than microseconds: the connection's `time_precision` is below 6, or the column keeps fewer digits than that setting.

The rate limiter is the exception, to keep it to one statement per attempt: after a lost reply it may count an attempt twice. It can refuse early, never late. Tests: `tests/lost_replies.rs` and `tests/review10_locks.rs`.

### When you see `LockOwnerInAnotherTenant` {#when-you-see-lockownerinanothertenant}

Only your own lock code raises it, when one owner token is taken in two places:

- one `Lock` value taken (`get`, `block`, `acquire`) inside one tenant's scope and then inside another's, or centrally, while the first still holds it;
- `restore_lock(name, owner)` with another tenant's owner token, then taking that lock.

Unique jobs never raise it, in either mode: each dispatch, each link of a chain and each `queue:retry` takes a new lock with a new random owner, and the worker only releases. `concurrent_dispatches_from_two_tenants_never_meet_another_tenants_lock_owner` in `tests/unique_jobs.rs` dispatches `unique` and `unique_for` jobs, a chain and a job the worker retries from two tenants at once, with the same unique IDs, and never sees it.

To fix it, take a new lock for each tenant: call `laravel::cache::lock(name, ttl)` (or `TenantCache::lock`) inside each scope rather than passing one `Lock` between scopes. Nothing is lost when it's raised: the first tenant keeps its lock and its record, and the second take holds nothing.

Before 0.2.0-beta.5, the background release used the central segment and the lock stayed held until its duration passed. From 0.2.0-beta.5 to 0.3.0-beta.1, the record was kept in the process's memory, so a release from another process still used the central segment.

### Tests {#tests}

Tests cover each framework feature through a `TenantStore` default store: `f6_framework_cache_entries_are_not_visible_across_tenants` (password-reset entries), `f6_two_tenants_hold_the_same_named_framework_lock`, `f6_the_rate_limiter_counts_per_tenant`, `f6_http_throttle_counts_per_tenant` and `f6_a_tenant_cannot_flush_the_shared_store`, in `tests/review.rs`; and `sound_tenant_store_segments_cannot_collide_or_share_locks` in `tests/review2.rs`. `tests/database_cache.rs` runs the same features through `tenancy-database` on each driver, and checks that a tenant's entry is a row in the central `cache` table. `a_cancelled_lock_get_frees_that_tenants_lock_on_every_store` cancels a `Lock::get` inside a tenant on the database, memory and Redis stores, and checks the tenant's lock is freed while another tenant's and central code's locks of the same name stay held. `tests/unique_jobs.rs` releases unique jobs' locks from a worker in a second application, as another process would; its Redis test runs when `TENANCY_TEST_REDIS_URL` is set. `tests/lock_records.rs` covers the records: another lock of the same owner, one owner in two tenants, a failed acquire that took the lock, and a stale record. `tests/login_throttle.rs` throttles logins on two tenants with a `TenantStore` and with a plain default store, in both modes. `tests/isolated_commands.rs` holds isolated commands' locks per tenant through `tenants:run`. `keys_longer_than_the_column_are_refused` and `the_database_store_refuses_a_tenant_connection` cover the store's checks.
