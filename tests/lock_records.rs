//! `TenantStore`'s lock-owner records: the record of which tenant took a lock, which a release
//! outside the scope (a unique job's worker, a cancelled `Lock::get`) uses to free that tenant's
//! lock. Each record is for one owner and one lock name, never replaced while its tenant holds
//! the lock, and kept when an acquire fails, since the lock may have been taken.

#![allow(missing_docs)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use laravel::cache::{MemoryStore, Store};
use laravel_rust_tenancy::cache::TenantStore;
use laravel_rust_tenancy::{TenancyError, Tenant, tenancy};

#[derive(Clone)]
struct Team(&'static str);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.into()
    }
}

const ACME: Team = Team("acme");
const GLOBEX: Team = Team("globex");
const TTL: Duration = Duration::from_secs(600);

/// Who holds `team`'s lock `name`. The store segments the name when it's called, so the call is
/// made inside the scope.
async fn holder<S: Store>(store: &S, team: &Team, name: &str) -> Option<String> {
    tenancy::run(team, async { store.lock_owner(name).await })
        .await
        .unwrap()
        .unwrap()
}

fn is_lock_owner_error(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(TenancyError::LockOwnerInAnotherTenant { .. })
    )
}

#[tokio::test]
async fn releasing_another_lock_of_the_same_owner_keeps_the_record() {
    let store = TenantStore::new(MemoryStore::default());
    tenancy::run(&ACME, async {
        assert!(store.acquire_lock("x", "owner", TTL).await.unwrap());
        // Not held: releases nothing, and must not forget `x`'s record.
        assert!(!store.release_lock("y", "owner").await.unwrap());
    })
    .await
    .unwrap();
    assert_eq!(holder(&store, &ACME, "x").await.as_deref(), Some("owner"));

    // The worker's release, outside the scope, still finds acme's lock.
    assert!(store.release_lock("x", "owner").await.unwrap());
    assert_eq!(holder(&store, &ACME, "x").await, None);
}

#[tokio::test]
async fn one_owner_cant_hold_the_same_lock_in_two_tenants() {
    let store = TenantStore::new(MemoryStore::default());
    tenancy::run(&ACME, async {
        assert!(store.acquire_lock("x", "owner", TTL).await.unwrap());
    })
    .await
    .unwrap();

    let error = tenancy::run(&GLOBEX, async {
        store.acquire_lock("x", "owner", TTL).await
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(is_lock_owner_error(&error), "{error}");
    assert_eq!(holder(&store, &GLOBEX, "x").await, None);

    // Centrally too, while acme holds it.
    let error = store.acquire_lock("x", "owner", TTL).await.unwrap_err();
    assert!(is_lock_owner_error(&error), "{error}");

    assert_eq!(holder(&store, &ACME, "x").await.as_deref(), Some("owner"));

    // The record is still acme's: a release outside the scope frees acme's lock.
    assert!(store.release_lock("x", "owner").await.unwrap());
    assert_eq!(holder(&store, &ACME, "x").await, None);

    // Once acme's lock is gone, its record no longer stands in globex's way.
    tenancy::run(&GLOBEX, async {
        assert!(store.acquire_lock("x", "owner", TTL).await.unwrap());
    })
    .await
    .unwrap();
    assert!(store.release_lock("x", "owner").await.unwrap());
    assert_eq!(holder(&store, &GLOBEX, "x").await, None);
}

#[tokio::test]
async fn another_tenants_failed_acquire_keeps_the_record() {
    let store = TenantStore::new(MemoryStore::default());
    tenancy::run(&ACME, async {
        assert!(store.acquire_lock("job", "acme-owner", TTL).await.unwrap());
    })
    .await
    .unwrap();
    tenancy::run(&GLOBEX, async {
        assert!(
            store
                .acquire_lock("job", "globex-owner", TTL)
                .await
                .unwrap()
        );
        // Globex tries acme's owner on its own, held, lock: refused, and acme's record stays.
        assert!(!store.acquire_lock("job", "acme-owner", TTL).await.unwrap());
    })
    .await
    .unwrap();

    assert!(store.release_lock("job", "acme-owner").await.unwrap());
    assert_eq!(holder(&store, &ACME, "job").await, None);
    assert_eq!(
        holder(&store, &GLOBEX, "job").await.as_deref(),
        Some("globex-owner")
    );
}

#[tokio::test]
async fn a_central_lock_of_an_owner_whose_tenant_lock_expired_replaces_the_record() {
    let store = TenantStore::new(MemoryStore::default());
    tenancy::run(&ACME, async {
        assert!(
            store
                .acquire_lock("x", "owner", Duration::from_millis(20))
                .await
                .unwrap()
        );
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Acme's lock expired; its record (which outlives it by a margin) is stale.
    assert!(store.acquire_lock("x", "owner", TTL).await.unwrap());
    assert!(store.release_lock("x", "owner").await.unwrap());
    assert!(store.acquire_lock("x", "other", TTL).await.unwrap());
}

/// A store whose tenant lock acquires take the lock and then fail, as a database insert that
/// commits before the connection drops does. Once dropped, reading the lock's owner fails too.
#[derive(Default)]
struct DroppedConnection {
    inner: MemoryStore,
    failing: Arc<AtomicBool>,
    dropped: AtomicBool,
}

impl DroppedConnection {
    fn failing(&self, name: &str) -> bool {
        self.failing.load(Ordering::SeqCst) && name.starts_with("tenant:")
    }
}

impl Store for DroppedConnection {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        self.inner.get(key).await
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        self.inner.put(key, value, ttl).await
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        self.inner.add(key, value, ttl).await
    }

    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        self.inner.increment(key, by).await
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        self.inner.forget(key).await
    }

    async fn flush(&self) -> laravel::Result<()> {
        self.inner.flush().await
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let taken = self.inner.acquire_lock(name, owner, ttl).await?;
        if self.failing(name) {
            assert!(taken);
            self.dropped.store(true, Ordering::SeqCst);
            return Err(laravel::Error::msg("connection lost"));
        }
        Ok(taken)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        self.inner.release_lock(name, owner).await
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        self.inner.force_release_lock(name).await
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        self.inner.refresh_lock(name, owner, ttl).await
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        if self.failing(name) && self.dropped.load(Ordering::SeqCst) {
            return Err(laravel::Error::msg("connection lost"));
        }
        self.inner.lock_owner(name).await
    }
}

#[tokio::test]
async fn a_failed_acquire_that_took_the_lock_keeps_its_record() {
    let failing = Arc::new(AtomicBool::new(false));
    let store = TenantStore::new(DroppedConnection {
        inner: MemoryStore::default(),
        failing: Arc::clone(&failing),
        dropped: AtomicBool::new(false),
    });
    tenancy::run(&ACME, async {
        failing.store(true, Ordering::SeqCst);
        assert!(store.acquire_lock("job", "owner", TTL).await.is_err());
        failing.store(false, Ordering::SeqCst);
    })
    .await
    .unwrap();
    assert_eq!(holder(&store, &ACME, "job").await.as_deref(), Some("owner"));

    // The framework releases it in the background, outside the scope: acme's lock is freed.
    assert!(store.release_lock("job", "owner").await.unwrap());
    assert_eq!(holder(&store, &ACME, "job").await, None);
}
