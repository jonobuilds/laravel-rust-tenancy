//! Remembering the tenants requests look up, for a short time, in this process's memory.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::resolvers::{IdentityWrite, TenantFinder};
use crate::{Tenant, TenantKey};

/// The most tenants one [`Remembered`] holds.
const CAPACITY: usize = 10_000;

/// A finder that remembers the tenants **requests** look up, for `lifetime`, in this process's
/// memory. By default every request loads its tenant from the central database.
///
/// ```
/// use std::time::Duration;
/// use laravel_rust_tenancy::middleware::InitializeTenancy;
/// use laravel_rust_tenancy::resolvers::{SubdomainResolver, find_with, remember};
/// use laravel_rust_tenancy::{Tenant, TenantKey};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// let teams = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) });
/// let middleware = InitializeTenancy::new(
///     SubdomainResolver::new(),
///     remember(teams, Duration::from_secs(30)),
/// );
/// ```
///
/// - **Only the middleware uses what's remembered.** Queued jobs, the package's commands and the
///   [`Tenants`](crate::Tenants) service always load the tenant, also when given this finder.
/// - **A change to the tenant's row takes up to `lifetime` to reach every process**: a deleted or
///   renamed tenant is served until then, and handlers see the old row. Call [`forget`] after a
///   change, for this process.
/// - **A tenant provisioned or deprovisioned** is forgotten at once by the process that did it.
///   In another, a remembered tenant that [tracks its database
///   identity](crate::Tenant::database_identity) is refused once its database is another one, and
///   the request that's refused forgets it. A process that already has the tenant's connection open
///   notices when it next checks it, within
///   [`readiness_revalidate_interval`](crate::TenancyConfig::readiness_revalidate_interval): until
///   then, a key given to a new tenant is served the new database with the old tenant's row.
/// - **Maintenance isn't remembered**: it's in the tenant's own database.
/// - A key with no tenant isn't remembered, so a new tenant is found at once.
///
/// Clones share what they remember. It holds up to 10,000 tenants.
pub fn remember<F: TenantFinder>(finder: F, lifetime: Duration) -> Remembered<F> {
    let cache = Arc::new(Cache {
        lifetime,
        state: Mutex::default(),
    });
    let shared: Arc<dyn Forget> = cache.clone();
    let mut caches = CACHES.lock().unwrap_or_else(PoisonError::into_inner);
    caches.retain(|cache| cache.strong_count() > 0);
    caches.push(Arc::downgrade(&shared));
    Remembered {
        finder: Arc::new(finder),
        cache,
    }
}

/// Make every [`remember`]ed finder in this process forget the tenant `key`, so its next request
/// loads it again. Call it after changing or deleting a tenant's row. Other processes keep what
/// they remember until its lifetime is over.
///
/// Inside a transaction, call it after the commit: a request in between would load, and
/// remember, the row as it was.
pub fn forget(key: &TenantKey) {
    let caches: Vec<Arc<dyn Forget>> = CACHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for cache in caches {
        cache.forget(key);
    }
}

/// Every live cache in the process, for [`forget`].
static CACHES: Mutex<Vec<Weak<dyn Forget>>> = Mutex::new(Vec::new());

trait Forget: Send + Sync {
    fn forget(&self, key: &TenantKey);
}

/// The [`TenantFinder`] that [`remember`] makes.
pub struct Remembered<F: TenantFinder> {
    finder: Arc<F>,
    cache: Arc<Cache<F::Tenant>>,
}

impl<F: TenantFinder> Clone for Remembered<F> {
    fn clone(&self) -> Self {
        Self {
            finder: Arc::clone(&self.finder),
            cache: Arc::clone(&self.cache),
        }
    }
}

impl<F: TenantFinder> std::fmt::Debug for Remembered<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remembered")
            .field("lifetime", &self.cache.lifetime)
            .finish_non_exhaustive()
    }
}

struct Cache<T> {
    lifetime: Duration,
    state: Mutex<State<T>>,
}

struct State<T> {
    tenants: HashMap<TenantKey, (Instant, T)>,
    /// How many times anything was forgotten. A lookup that began before is stale: what it
    /// loaded may be from before the change.
    forgotten: u64,
}

impl<T> Default for State<T> {
    fn default() -> Self {
        Self {
            tenants: HashMap::new(),
            forgotten: 0,
        }
    }
}

impl<T: Tenant> Cache<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The remembered tenant, or the count to give [`store`](Self::store) once it's loaded.
    fn get(&self, key: &TenantKey) -> Result<T, u64> {
        let state = self.lock();
        match state.tenants.get(key) {
            Some((loaded, tenant)) if loaded.elapsed() < self.lifetime => Ok(tenant.clone()),
            _ => Err(state.forgotten),
        }
    }

    /// Remember `tenant`, loaded by a lookup that began at `began`, unless something was
    /// forgotten since.
    fn store(&self, key: &TenantKey, tenant: T, began: Instant, forgotten: u64) {
        let mut state = self.lock();
        if state.forgotten != forgotten {
            return;
        }
        if state.tenants.len() >= CAPACITY && !state.tenants.contains_key(key) {
            state
                .tenants
                .retain(|_, (loaded, _)| loaded.elapsed() < self.lifetime);
            if state.tenants.len() >= CAPACITY {
                state.tenants.clear();
            }
        }
        state.tenants.insert(key.clone(), (began, tenant));
    }
}

impl<T: Tenant> Forget for Cache<T> {
    fn forget(&self, key: &TenantKey) {
        let mut state = self.lock();
        state.forgotten += 1;
        state.tenants.remove(key);
    }
}

impl<F: TenantFinder> TenantFinder for Remembered<F> {
    type Tenant = F::Tenant;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Self::Tenant>> {
        self.finder.find(key).await
    }

    async fn __find_for_request(&self, key: &TenantKey) -> laravel::Result<Option<Self::Tenant>> {
        let forgotten = match self.cache.get(key) {
            Ok(tenant) => return Ok(Some(tenant)),
            Err(forgotten) => forgotten,
        };
        let began = Instant::now();
        let tenant = self.finder.find(key).await?;
        // Another tenant than the one asked for is refused by the caller, never remembered.
        if let Some(tenant) = &tenant
            && tenant.tenant_key() == key.as_str()
        {
            self.cache.store(key, tenant.clone(), began, forgotten);
        }
        Ok(tenant)
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Self::Tenant>> {
        self.finder.chunk(after, limit).await
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        self.finder
            .store_database_identity(key, expected, identity)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct Team(String);

    impl Tenant for Team {
        fn tenant_key(&self) -> String {
            self.0.clone()
        }
    }

    fn cache(lifetime: Duration) -> Cache<Team> {
        Cache {
            lifetime,
            state: Mutex::default(),
        }
    }

    fn key(key: &str) -> TenantKey {
        TenantKey::parse(key).unwrap()
    }

    #[test]
    fn a_lookup_that_began_before_a_forget_is_not_remembered() {
        let cache = cache(Duration::from_secs(60));
        let acme = key("acme");
        let began = Instant::now();
        let forgotten = cache.get(&acme).unwrap_err();
        // The row changes while the lookup is on its way.
        cache.forget(&acme);
        cache.store(&acme, Team("acme".into()), began, forgotten);
        assert!(cache.get(&acme).is_err());
    }

    #[test]
    fn a_full_cache_starts_again() {
        let cache = cache(Duration::from_secs(60));
        for n in 0..CAPACITY {
            let name = format!("t{n}");
            cache.store(&key(&name), Team(name.clone()), Instant::now(), 0);
        }
        assert!(cache.get(&key("t0")).is_ok());
        cache.store(&key("one_more"), Team("one_more".into()), Instant::now(), 0);
        assert_eq!(cache.lock().tenants.len(), 1);
    }
}
