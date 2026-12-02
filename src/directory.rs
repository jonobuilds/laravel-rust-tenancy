//! The application's tenants as a service, for console commands and other code that doesn't
//! know the tenant type.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use crate::resolvers::TenantFinder;
use crate::{TenancyError, Tenant, TenantKey, tenancy};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The application's [`TenantFinder`], with its tenant type erased, registered as a service.
///
/// The package's console commands resolve it, so register it in the application:
///
/// ```no_run
/// use laravel::Application;
/// use laravel_rust_tenancy::resolvers::find_with;
/// use laravel_rust_tenancy::{Tenant, TenantKey, Tenants};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// let app = Application::configure()
///     .with_services(|app| {
///         app.instance(Tenants::new(find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) })));
///     })
///     .create();
/// ```
#[derive(Clone)]
pub struct Tenants {
    finder: Arc<dyn Directory>,
}

impl std::fmt::Debug for Tenants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tenants")
    }
}

/// One tenant from [`Tenants`]: its key and connection name, and a way to run work as it.
#[derive(Clone)]
pub struct TenantEntry {
    key: TenantKey,
    connection_name: String,
    run: RunAs,
}

/// Runs a future as one tenant.
type RunAs = Arc<dyn Fn(Work) -> Work + Send + Sync>;

/// Work run as a tenant.
type Work = BoxFuture<'static, laravel::Result<()>>;

impl std::fmt::Debug for TenantEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantEntry")
            .field("key", &self.key)
            .field("connection_name", &self.connection_name)
            .finish_non_exhaustive()
    }
}

impl TenantEntry {
    fn new<T: Tenant>(tenant: T) -> laravel::Result<Self> {
        let key = TenantKey::parse(tenant.tenant_key())?;
        let connection_name = tenant.connection_name();
        let run = Arc::new(move |work: BoxFuture<'static, laravel::Result<()>>| {
            let tenant = tenant.clone();
            Box::pin(async move { tenancy::run(&tenant, work).await? }) as BoxFuture<'static, _>
        });

        Ok(Self {
            key,
            connection_name,
            run,
        })
    }

    /// The tenant's key.
    #[must_use]
    pub const fn key(&self) -> &TenantKey {
        &self.key
    }

    /// The tenant's connection name in database-per-tenant mode.
    #[must_use]
    pub fn connection_name(&self) -> &str {
        &self.connection_name
    }

    /// Run `work` as this tenant, as [`tenancy::run`] does with the application's own tenant
    /// type, so [`tenancy::current`] returns that type inside `work`.
    ///
    /// # Errors
    ///
    /// Returns `work`'s error, or an error when the tenant scope can't be entered.
    pub async fn run(
        &self,
        work: impl Future<Output = laravel::Result<()>> + Send + 'static,
    ) -> laravel::Result<()> {
        (self.run)(Box::pin(work)).await
    }
}

trait Directory: Send + Sync + 'static {
    fn find<'a>(
        &'a self,
        key: &'a TenantKey,
    ) -> BoxFuture<'a, laravel::Result<Option<TenantEntry>>>;

    fn chunk<'a>(
        &'a self,
        after: Option<&'a TenantKey>,
        limit: NonZeroUsize,
    ) -> BoxFuture<'a, laravel::Result<Vec<TenantEntry>>>;
}

impl<F: TenantFinder> Directory for F {
    fn find<'a>(
        &'a self,
        key: &'a TenantKey,
    ) -> BoxFuture<'a, laravel::Result<Option<TenantEntry>>> {
        Box::pin(async move {
            TenantFinder::find(self, key)
                .await?
                .map(TenantEntry::new)
                .transpose()
        })
    }

    fn chunk<'a>(
        &'a self,
        after: Option<&'a TenantKey>,
        limit: NonZeroUsize,
    ) -> BoxFuture<'a, laravel::Result<Vec<TenantEntry>>> {
        Box::pin(async move {
            let tenants = TenantFinder::chunk(self, after, limit).await?;
            let entries = tenants
                .into_iter()
                .take(limit.get())
                .map(TenantEntry::new)
                .collect::<laravel::Result<Vec<_>>>()?;
            check_order(after, &entries)?;
            Ok(entries)
        })
    }
}

/// Fail unless `entries` are in strictly ascending key order after `after`, so walking chunks
/// always moves forward.
fn check_order(after: Option<&TenantKey>, entries: &[TenantEntry]) -> laravel::Result<()> {
    let mut previous = after;
    for entry in entries {
        if let Some(previous) = previous
            && entry.key <= *previous
        {
            return Err(TenancyError::ChunkOutOfOrder {
                after: previous.to_string(),
                key: entry.key.to_string(),
            }
            .into_error());
        }
        previous = Some(&entry.key);
    }
    Ok(())
}

impl Tenants {
    /// Wrap the application's finder.
    pub fn new<F: TenantFinder>(finder: F) -> Self {
        Self {
            finder: Arc::new(finder),
        }
    }

    /// The tenant with `key`, if the finder knows it.
    ///
    /// # Errors
    ///
    /// Returns the finder's error, or [`TenancyError::InvalidKey`] when the tenant it returns has
    /// an invalid key.
    pub async fn find(&self, key: &TenantKey) -> laravel::Result<Option<TenantEntry>> {
        self.finder.find(key).await
    }

    /// The next chunk of up to `limit` tenants after `after`, in key order.
    ///
    /// # Errors
    ///
    /// Returns the finder's error, [`TenancyError::NotEnumerable`] when the finder can't
    /// enumerate, or [`TenancyError::ChunkOutOfOrder`] when the chunk isn't in key order.
    pub async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<TenantEntry>> {
        self.finder.chunk(after, limit).await
    }

    /// A cursor over every tenant in key order, reading `chunk_size` at a time.
    ///
    /// ```no_run
    /// # async fn example(tenants: &laravel_rust_tenancy::Tenants) -> laravel::Result<()> {
    /// let mut walk = tenants.walk(std::num::NonZeroUsize::new(100).unwrap());
    /// while let Some(chunk) = walk.next_chunk().await? {
    ///     for tenant in chunk {
    ///         println!("{}", tenant.key());
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn walk(&self, chunk_size: NonZeroUsize) -> TenantWalk<'_> {
        TenantWalk {
            tenants: self,
            chunk_size,
            after: None,
            done: false,
        }
    }

    /// Call `visit` with every tenant in key order, reading `chunk_size` at a time and waiting for
    /// each call before the next.
    ///
    /// # Errors
    ///
    /// Returns the first error from reading a chunk. `visit` handles its own errors, so one
    /// tenant's failure doesn't stop the walk.
    pub async fn each<Fut>(
        &self,
        chunk_size: NonZeroUsize,
        mut visit: impl FnMut(TenantEntry) -> Fut,
    ) -> laravel::Result<()>
    where
        Fut: Future<Output = ()>,
    {
        let mut walk = self.walk(chunk_size);
        while let Some(chunk) = walk.next_chunk().await? {
            for entry in chunk {
                visit(entry).await;
            }
        }
        Ok(())
    }
}

/// A cursor over every tenant, from [`Tenants::walk`].
#[derive(Debug)]
pub struct TenantWalk<'a> {
    tenants: &'a Tenants,
    chunk_size: NonZeroUsize,
    after: Option<TenantKey>,
    done: bool,
}

impl TenantWalk<'_> {
    /// The next non-empty chunk, or `None` once every tenant has been returned.
    ///
    /// # Errors
    ///
    /// As [`Tenants::chunk`].
    pub async fn next_chunk(&mut self) -> laravel::Result<Option<Vec<TenantEntry>>> {
        if self.done {
            return Ok(None);
        }
        let chunk = self
            .tenants
            .chunk(self.after.as_ref(), self.chunk_size)
            .await?;
        self.done = chunk.len() < self.chunk_size.get();
        let Some(last) = chunk.last() else {
            self.done = true;
            return Ok(None);
        };
        self.after = Some(last.key.clone());
        Ok(Some(chunk))
    }
}
