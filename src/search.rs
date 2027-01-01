//! Search as the current tenant.
//!
//! Needs the `search` feature, which turns on the framework's own.
//!
//! On the framework's `database` engine, the default, a search is a query on the model's table, so
//! in database-per-tenant mode it already runs in the tenant's database. An engine outside the
//! database keeps one index per model for the whole application, so every tenant's rows are in it
//! together. [`TenantIndexes`] gives each tenant its own, on an engine the application registers.
//!
//! The framework's own Meilisearch, Typesense and Turbopuffer engines can't be wrapped: they
//! aren't public. Don't use them for a model whose rows belong to tenants.

use laravel::search::{Document, Engine, Hits, Index, Search};
use serde_json::Value as Json;

use crate::tenancy;

/// A search engine whose indexes are the current tenant's own.
///
/// Wrap the engine where the application registers it. Inside a tenant's scope every index is
/// named `t4_acme_posts`: the length of the tenant's key, the key, and the model's index (with
/// `SEARCH_PREFIX` before it all). The length keeps two tenants' names apart whatever their keys and indexes
/// are. Outside a tenant, an index keeps its own name.
///
/// ```
/// # use laravel::search::{Document, Engine, Hits, Index, Search};
/// # struct Algolia;
/// # impl Engine for Algolia {
/// #   async fn upsert(&self, _: &Index, _: &[Document]) -> laravel::Result<()> { Ok(()) }
/// #   async fn delete(&self, _: &Index, _: &[serde_json::Value]) -> laravel::Result<()> { Ok(()) }
/// #   async fn search(&self, _: &Index, _: &Search) -> laravel::Result<Hits> { Ok(Hits::new(Vec::new(), 0)) }
/// #   async fn flush(&self, _: &Index) -> laravel::Result<()> { Ok(()) }
/// #   async fn sync_index(&self, _: &Index) -> laravel::Result<()> { Ok(()) }
/// #   async fn delete_index(&self, _: &str) -> laravel::Result<bool> { Ok(false) }
/// # }
/// use laravel::Application;
/// use laravel_rust_tenancy::search::TenantIndexes;
///
/// Application::configure().with_services(|app| {
///     app.search().extend("algolia", |_app, _definition| async move {
///         Ok(TenantIndexes::new(Algolia))
///     });
/// });
/// ```
///
/// **Leave `SEARCH_QUEUE` off.** The framework queues a sync as a job of its own, which carries no
/// tenant: the worker reads the row from the central database and writes the central index.
///
/// The engine makes a tenant's index on its first document, as `Engine::upsert` asks it to. Delete
/// a closed tenant's by its whole name, outside a tenant: `search:delete-index t4_acme_posts`.
#[derive(Debug, Clone)]
pub struct TenantIndexes<E> {
    engine: E,
}

impl<E: Engine> TenantIndexes<E> {
    /// `engine`, with its indexes named for the current tenant.
    #[must_use]
    pub const fn new(engine: E) -> Self {
        Self { engine }
    }
}

/// `name`, which starts with the application's `prefix`, as `tenant`'s own. The prefix stays first:
/// `search:delete-index` puts it before any name that doesn't start with it.
fn named(name: &str, prefix: &str, tenant: Option<&str>) -> String {
    let rest = name.strip_prefix(prefix).unwrap_or(name);
    tenant.map_or_else(
        || name.to_owned(),
        |key| format!("{prefix}t{}_{key}_{rest}", key.len()),
    )
}

fn current_name(name: &str) -> String {
    let prefix = laravel::config()
        .section::<laravel::config::search::Search>()
        .prefix
        .clone();
    named(name, &prefix, tenancy::current_key().as_deref())
}

fn current(index: &Index) -> Index {
    Index {
        name: current_name(&index.name),
        ..index.clone()
    }
}

impl<E: Engine> Engine for TenantIndexes<E> {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> laravel::Result<()> {
        self.engine.upsert(&current(index), documents).await
    }

    async fn delete(&self, index: &Index, keys: &[Json]) -> laravel::Result<()> {
        self.engine.delete(&current(index), keys).await
    }

    async fn search(&self, index: &Index, search: &Search) -> laravel::Result<Hits> {
        self.engine.search(&current(index), search).await
    }

    async fn flush(&self, index: &Index) -> laravel::Result<()> {
        self.engine.flush(&current(index)).await
    }

    async fn sync_index(&self, index: &Index) -> laravel::Result<()> {
        self.engine.sync_index(&current(index)).await
    }

    async fn delete_index(&self, name: &str) -> laravel::Result<bool> {
        self.engine.delete_index(&current_name(name)).await
    }
}

#[cfg(test)]
mod tests {
    use super::named;

    #[test]
    fn two_tenants_never_share_a_name() {
        assert_eq!(named("posts", "", None), "posts");
        assert_eq!(named("posts", "", Some("acme")), "t4_acme_posts");
        assert_eq!(
            named("staging_posts", "staging_", Some("acme")),
            "staging_t4_acme_posts"
        );
        assert_ne!(
            named("b_posts", "", Some("a")),
            named("posts", "", Some("a_b"))
        );
    }
}
