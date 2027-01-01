# Search

## Introduction

Laravel Rust can search models through the database or through a search engine beside it. This page covers keeping one tenant's results out of another's. Turn on the package's `search` feature, which turns on the framework's own:

```toml
laravel-rust-tenancy = { version = "0.7.0-beta.3", features = ["postgres", "search"] }
```

## Searching in the database {#database}

The framework's `database` engine, the default, runs a search as a query on the model's table. In database-per-tenant mode that's the tenant's own table, so there's nothing to set up: search inside the tenant's scope, as for any other query.

## Search engines {#engines}

An engine outside the database keeps one index per model for the whole application, with every tenant's rows together. Wrap the engine with `TenantIndexes` where you register it, and each tenant gets an index of its own:

```rust
use laravel_rust_tenancy::search::TenantIndexes;

// In `with_services`; `Algolia` is your own `laravel::search::Engine`:
app.search().extend("algolia", |_app, _definition| async move {
    Ok(TenantIndexes::new(Algolia))
});
```

Inside `acme`'s scope, the index `posts` is `t4_acme_posts`: the length of the key, the key, and the model's index. With `SEARCH_PREFIX=staging_` it's `staging_t4_acme_posts`. Outside a tenant an index keeps its own name.

- **Leave `SEARCH_QUEUE` off.** The framework syncs a queued model in a job of its own that carries no tenant, so it would read the central database and write the central index.
- **Delete a removed tenant's indexes yourself**, outside a tenant. The command adds `SEARCH_PREFIX` itself: `cargo run -- search:delete-index t4_acme_posts`.

::: warning The framework's own Meilisearch, Typesense and Turbopuffer engines can't be wrapped.
They aren't public in this framework version, so they'd keep every tenant's rows in one index. Don't use them for a model whose rows belong to tenants.
:::
