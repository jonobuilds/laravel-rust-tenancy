//! An application's async function from a tenant's key to something of the tenant's own, kept in
//! the configuration.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::{TenantKey, tenancy};

type Found<T> = Pin<Box<dyn Future<Output = laravel::Result<Option<T>>> + Send>>;

/// The function. Two are equal when they're the same one, so a configuration equals its clones.
pub(crate) struct Lookup<T>(Arc<dyn Fn(TenantKey) -> Found<T> + Send + Sync>);

impl<T> Lookup<T> {
    pub(crate) fn new<F, Fut>(find: F) -> Self
    where
        F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Option<T>>> + Send + 'static,
    {
        Self(Arc::new(move |key| Box::pin(find(key))))
    }

    /// What the function gives for `key`. It runs centrally, whatever the scope, as a finder does.
    pub(crate) async fn find(&self, key: &TenantKey) -> laravel::Result<Option<T>> {
        Box::pin(tenancy::central((self.0)(key.clone()))).await
    }
}

impl<T> Clone for Lookup<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> PartialEq for Lookup<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for Lookup<T> {}

impl<T> std::fmt::Debug for Lookup<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lookup")
    }
}
