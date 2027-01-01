//! The application's tenants as a service, for console commands and other code that doesn't
//! know the tenant type.

use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;

use crate::connections::Purpose;
use crate::resolvers::{IdentityWrite, TenantFinder};
use crate::{StoredIdentity, TenancyError, Tenant, TenantKey, tenancy};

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
    identity: StoredIdentity,
    place: crate::placement::Placement,
    run: RunAs,
}

/// Runs a future as one tenant, for a purpose.
type RunAs = Arc<dyn Enter>;

/// Work run as a tenant. It may borrow from its caller, such as a command's console.
type Work<'a> = BoxFuture<'a, laravel::Result<()>>;

/// Enters one tenant's scope around work, with the tenant's own type erased.
trait Enter: Send + Sync {
    fn enter<'a>(&'a self, work: Work<'a>, purpose: Purpose) -> Work<'a>;
}

/// The application's tenant value, behind [`Enter`].
struct EnterAs<T>(T);

impl<T: Tenant> Enter for EnterAs<T> {
    fn enter<'a>(&'a self, work: Work<'a>, purpose: Purpose) -> Work<'a> {
        Box::pin(async move { tenancy::run_as(&self.0, purpose, work).await? })
    }
}

impl std::fmt::Debug for TenantEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantEntry")
            .field("key", &self.key)
            .field("connection_name", &self.connection_name)
            .field("identity", &self.identity)
            .field("server", &self.place.server())
            .finish_non_exhaustive()
    }
}

impl TenantEntry {
    pub(crate) fn new<T: Tenant>(tenant: T) -> laravel::Result<Self> {
        let key = TenantKey::parse(tenant.tenant_key())?;
        let connection_name = tenant.connection_name();
        let identity = tenant.database_identity();
        let place = crate::placement::Placement::of(&tenant, &key);
        let run: RunAs = Arc::new(EnterAs(tenant));

        Ok(Self {
            key,
            connection_name,
            identity,
            place,
            run,
        })
    }

    /// This entry with `identity` as its stored identity: for continuing a claim, which has just
    /// stored it.
    pub(crate) fn with_identity(&self, identity: StoredIdentity) -> Self {
        Self {
            identity,
            ..self.clone()
        }
    }

    /// The database identity the application stored for the tenant, as
    /// [`Tenant::database_identity`] returned it when the tenant was loaded.
    #[must_use]
    pub const fn database_identity(&self) -> &StoredIdentity {
        &self.identity
    }

    /// The registered database server the tenant's database is on, as
    /// [`Tenant::database_server`] returned it, or `None` for the default server.
    #[must_use]
    pub fn database_server(&self) -> Option<&str> {
        self.place.server()
    }

    /// Where the tenant's database is.
    pub(crate) const fn placement(&self) -> &crate::placement::Placement {
        &self.place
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
        work: impl Future<Output = laravel::Result<()>> + Send,
    ) -> laravel::Result<()> {
        self.run.enter(Box::pin(work), Purpose::Request).await
    }

    /// [`run`](Self::run) for provisioning, which may enter a tenant that isn't ready yet.
    pub(crate) async fn run_provisioning(
        &self,
        work: impl Future<Output = laravel::Result<()>> + Send,
    ) -> laravel::Result<()> {
        self.run.enter(Box::pin(work), Purpose::Provisioning).await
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

    fn store_identity<'a>(
        &'a self,
        key: &'a TenantKey,
        expected: Option<&'a str>,
        identity: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<IdentityWrite>>;
}

impl<F: TenantFinder> Directory for F {
    fn find<'a>(
        &'a self,
        key: &'a TenantKey,
    ) -> BoxFuture<'a, laravel::Result<Option<TenantEntry>>> {
        Box::pin(async move {
            crate::resolvers::find_exact(self, key)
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
            let tenants = tenancy::looking_up(TenantFinder::chunk(self, after, limit)).await?;
            let entries = tenants
                .into_iter()
                .take(limit.get())
                .map(TenantEntry::new)
                .collect::<laravel::Result<Vec<_>>>()?;
            check_order(after, &entries)?;
            Ok(entries)
        })
    }

    fn store_identity<'a>(
        &'a self,
        key: &'a TenantKey,
        expected: Option<&'a str>,
        identity: Option<String>,
    ) -> BoxFuture<'a, laravel::Result<IdentityWrite>> {
        Box::pin(TenantFinder::store_database_identity(
            self, key, expected, identity,
        ))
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
    /// Provision a **new** tenant: create its database, run the tenant migrations (the
    /// [`TenantMigrations`](crate::migrations::TenantMigrations) service, when the application
    /// registers one), and mark it ready, so requests for it stop failing with
    /// [`TenancyError::TenantNotReady`]. Database-per-tenant mode only.
    ///
    /// The database must not exist. When it does (a previous tenant with this key whose database
    /// wasn't dropped, or a concurrent call that created it first), this fails with
    /// [`TenancyError::DatabaseExists`] and leaves it alone: a new tenant never adopts an
    /// existing database, or its data. To carry on with a tenant whose provisioning stopped
    /// part-way, use [`resume_provisioning`](Self::resume_provisioning).
    ///
    /// The run holds the tenant's migration lock, and the tenant stays not ready until it
    /// finishes. See [`provisioning`](crate::provisioning) for how readiness is decided.
    ///
    /// The report carries the new database's [identity](crate::Tenant::database_identity). The
    /// finder's [`store_database_identity`](TenantFinder::store_database_identity) is called
    /// with it as soon as the marker is written, before the migrations run; a finder that
    /// doesn't implement it leaves storing the identity to the application.
    ///
    /// ```no_run
    /// # use laravel_rust_tenancy::{Tenant, Tenants};
    /// # #[derive(Clone)] struct Team(String);
    /// # impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
    /// # async fn example(tenants: &Tenants) -> laravel::Result<()> {
    /// let acme = Team("acme".into());
    /// let report = tenants.provision(&acme).await?;
    /// println!("{report}"); // created database tenant_acme; migrated …
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`TenancyError::RequiresDatabaseMode`] in single-database mode,
    /// [`TenancyError::ProtectedDatabase`] when the tenant's database is the central or template
    /// connection's, [`TenancyError::DatabaseExists`] when it exists, and any error creating,
    /// migrating or marking the database.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn provision<T: Tenant>(
        &self,
        tenant: &T,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        let tenant = TenantEntry::new(tenant.clone())?;
        self.provision_entry(&tenant).await
    }

    /// Provision a **new** tenant from the pending pool (see [`pending`](crate::pending)):
    /// claim a database made and migrated ahead of time, rename it to the tenant's, run the
    /// migrations added since, and mark it ready. PostgreSQL and SQLite, database-per-tenant
    /// mode.
    ///
    /// When the pool is off or empty, or every candidate was stale or spoiled (each dropped with
    /// a warning and a [`PendingDatabaseDiscarded`](crate::pending::PendingDatabaseDiscarded)
    /// event), it provisions as [`provision`](Self::provision) does, and the report's
    /// [`from_pool`](crate::provisioning::ProvisionReport::from_pool) is `false`.
    ///
    /// ```no_run
    /// # use laravel_rust_tenancy::{Tenant, Tenants};
    /// # #[derive(Clone)] struct Team(String);
    /// # impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
    /// # async fn example(tenants: &Tenants) -> laravel::Result<()> {
    /// let report = tenants.provision_from_pending(&Team("acme".into())).await?;
    /// println!("{report}; from the pool: {}", report.from_pool);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`TenancyError::DatabaseExists`] when the tenant's database already exists (it's never
    /// adopted, and nothing falls back), [`TenancyError::PendingDatabases`] on MySQL, in
    /// single-database mode, with clashing prefixes or for a tenant with an identity already
    /// stored, and what [`provision`](Self::provision) returns.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn provision_from_pending<T: Tenant>(
        &self,
        tenant: &T,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        let tenant = TenantEntry::new(tenant.clone())?;
        self.provision_from_pending_entry(&tenant).await
    }

    /// [`provision_from_pending`](Self::provision_from_pending) for a tenant from
    /// [`find`](Self::find) or [`chunk`](Self::chunk).
    ///
    /// # Errors
    ///
    /// As [`provision_from_pending`](Self::provision_from_pending).
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn provision_from_pending_entry(
        &self,
        tenant: &TenantEntry,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        Box::pin(crate::pending::provision(tenant, self)).await
    }

    /// [`provision`](Self::provision) for a tenant from [`find`](Self::find) or
    /// [`chunk`](Self::chunk).
    ///
    /// # Errors
    ///
    /// As [`provision`](Self::provision).
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn provision_entry(
        &self,
        tenant: &TenantEntry,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        crate::provisioning::provision(
            tenant,
            crate::provisioning::Steps {
                create: true,
                existing: crate::provisioning::Existing::Refuse,
                migrate: true,
            },
            "Tenants::provision",
            Some(self),
        )
        .await
    }

    /// Continue or repair an **existing** tenant's provisioning: create its database if it's
    /// missing, run the pending tenant migrations, and mark it ready. Database-per-tenant mode
    /// only.
    ///
    /// It's safe to call again after a partial failure on every driver: a database that exists
    /// is kept, migrations that ran are skipped, and the tenant stays not ready until a run
    /// finishes. (On MySQL a migration that failed part-way is reported as partially applied and
    /// must be repaired first; see [`migrations`](crate::migrations).) A ready tenant is never
    /// made unready.
    ///
    /// A database that is already marked ready is refused with
    /// [`TenancyError::AlreadyProvisioned`] unless `if_ready` is [`IfReady::Migrate`]: only the
    /// caller knows whether a ready database is this tenant's own (`tenants:migrate`) or was left
    /// behind by an earlier owner of the key. The [`ProvisionTenant`] job refuses.
    ///
    /// When the tenant [tracks its database identity](crate::Tenant::database_identity), an
    /// existing database whose identity isn't the stored one, or a ready database when none is
    /// stored, is refused with [`TenancyError::DatabaseIdentityMismatch`] whatever `if_ready`
    /// says.
    ///
    /// [`IfReady::Migrate`]: crate::provisioning::IfReady::Migrate
    /// [`ProvisionTenant`]: crate::provisioning::ProvisionTenant
    ///
    /// ```no_run
    /// # use laravel_rust_tenancy::{Tenant, Tenants};
    /// use laravel_rust_tenancy::provisioning::IfReady;
    /// # #[derive(Clone)] struct Team(String);
    /// # impl Tenant for Team { fn tenant_key(&self) -> String { self.0.clone() } }
    /// # async fn example(tenants: &Tenants) -> laravel::Result<()> {
    /// // Provisioning stopped part-way: carry on.
    /// tenants.resume_provisioning(&Team("acme".into()), IfReady::Refuse).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`TenancyError::RequiresDatabaseMode`] in single-database mode,
    /// [`TenancyError::ProtectedDatabase`] when the tenant's database is the central or template
    /// connection's, [`TenancyError::AlreadyProvisioned`] as described, and any error creating,
    /// migrating or marking the database.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn resume_provisioning<T: Tenant>(
        &self,
        tenant: &T,
        if_ready: crate::provisioning::IfReady,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        let tenant = TenantEntry::new(tenant.clone())?;
        self.resume_provisioning_entry(&tenant, if_ready).await
    }

    /// [`resume_provisioning`](Self::resume_provisioning) for a tenant from [`find`](Self::find)
    /// or [`chunk`](Self::chunk).
    ///
    /// # Errors
    ///
    /// As [`resume_provisioning`](Self::resume_provisioning).
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn resume_provisioning_entry(
        &self,
        tenant: &TenantEntry,
        if_ready: crate::provisioning::IfReady,
    ) -> laravel::Result<crate::provisioning::ProvisionReport> {
        crate::provisioning::provision(
            tenant,
            crate::provisioning::Steps {
                create: true,
                existing: crate::provisioning::Existing::Continue(if_ready),
                migrate: true,
            },
            "Tenants::resume_provisioning",
            Some(self),
        )
        .await
    }

    /// Deprovision `tenant`: clear its stored database identity through the finder's
    /// [`store_database_identity`](TenantFinder::store_database_identity), close this process's
    /// pools for it and drop its database, if it exists. Refuses the central and template
    /// connections' databases, as `tenants:drop-database` does. Database-per-tenant mode only.
    ///
    /// The identity is cleared first, so every process refuses the tenant from its next request,
    /// whatever its revalidation interval, and a database provisioned again under the key is
    /// never served on the old row's identity.
    ///
    /// **To remove a tenant, deprovision it first, then delete its row.** Deleting the row first
    /// leaves an orphaned database that [`provision`](Self::provision) refuses for the next
    /// tenant with the key, until `tenants:drop-database --orphan` drops it.
    ///
    /// A request still running for the tenant loses its database: its next query fails. It never
    /// reaches the central database or another tenant's. Later requests for a tenant whose row
    /// remains fail with [`TenancyError::TenantNotReady`].
    ///
    /// # Errors
    ///
    /// [`TenancyError::RequiresDatabaseMode`] in single-database mode,
    /// [`TenancyError::ProtectedDatabase`] for the central or template database, and any error
    /// dropping it.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub async fn deprovision<T: Tenant>(
        &self,
        tenant: &T,
    ) -> laravel::Result<crate::provisioning::DeprovisionReport> {
        let key = TenantKey::parse(tenant.tenant_key())?;
        crate::provisioning::deprovision(
            &key,
            &crate::placement::Placement::of(tenant, &key),
            &tenant.connection_name(),
            "Tenants::deprovision",
            Some(self),
        )
        .await
    }

    /// Replace the tenant `key`'s stored database identity `expected` with `identity` (`None`
    /// clears it), through the finder's compare-and-set
    /// [`store_database_identity`](TenantFinder::store_database_identity), on the central
    /// connection. Nothing is written when they're equal.
    ///
    /// After the finder reports [`IdentityWrite::Written`], the tenant is loaded again and its
    /// [`database_identity`](crate::Tenant::database_identity) compared with `identity` in Rust,
    /// byte for byte. [`IdentityWrite::Conflict`] fails with
    /// [`TenancyError::IdentityConflict`], unless the row already stores `identity`: the
    /// framework repeats a write whose reply was lost, and the second run no longer finds
    /// `expected`. An identity is random and made for one run, so a row that holds it was
    /// written by that run. A row found *cleared* says nothing of who cleared it, so it stays a
    /// conflict: two deprovisions must not both go on to drop. [`IdentityWrite::Ignored`] (a
    /// finder that doesn't store identities) succeeds without a check.
    pub(crate) async fn swap_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<()> {
        if expected == identity.as_deref() {
            return self.verify_identity(key, identity.as_deref()).await;
        }
        // This process's requests load the row again: before the write, so none is remembered as
        // it was while the write is on its way, and after it.
        crate::resolvers::forget(key);
        let wrote = Box::pin(tenancy::central(self.finder.store_identity(
            key,
            expected,
            identity.clone(),
        )))
        .await?;
        crate::resolvers::forget(key);
        match wrote {
            IdentityWrite::Ignored => Ok(()),
            IdentityWrite::Conflict => {
                let entry = Box::pin(tenancy::central(self.finder.find(key))).await?;
                let ours = matches!(
                    (entry.as_ref().map(TenantEntry::database_identity), &identity),
                    (Some(StoredIdentity::Stored(stored)), Some(identity)) if stored == identity
                );
                if ours {
                    return Ok(());
                }
                Err(TenancyError::IdentityConflict {
                    key: key.to_string(),
                }
                .into_error())
            }
            IdentityWrite::Written => self.verify_identity(key, identity.as_deref()).await,
        }
    }

    /// Put the tenant `key`'s stored identity back to `previous` after a run that stored `wrote`
    /// failed, by [compare-and-set](Self::swap_identity), so a row another run has changed since
    /// is left alone. A row that already holds `previous`, cleared or not, is what's wanted,
    /// whoever wrote it.
    pub(crate) async fn restore_identity(
        &self,
        key: &TenantKey,
        wrote: &str,
        previous: Option<String>,
    ) -> laravel::Result<()> {
        let restored = self.swap_identity(key, Some(wrote), previous.clone()).await;
        match restored {
            Err(error)
                if matches!(
                    error.downcast_ref(),
                    Some(TenancyError::IdentityConflict { .. })
                ) =>
            {
                self.verify_identity(key, previous.as_deref()).await
            }
            restored => restored,
        }
    }

    /// Fail with [`TenancyError::IdentityConflict`] unless the tenant `key`'s row, loaded again
    /// on the central connection, stores exactly `identity` (`None`: none stored).
    pub(crate) async fn verify_identity(
        &self,
        key: &TenantKey,
        identity: Option<&str>,
    ) -> laravel::Result<()> {
        let entry = Box::pin(tenancy::central(self.finder.find(key))).await?;
        let holds = match entry.as_ref().map(TenantEntry::database_identity) {
            Some(StoredIdentity::Stored(stored)) => identity == Some(stored.as_str()),
            Some(StoredIdentity::NotStored) => identity.is_none(),
            // An untracked tenant stores nothing to compare.
            Some(StoredIdentity::Untracked) => true,
            None => false,
        };
        if holds {
            Ok(())
        } else {
            Err(TenancyError::IdentityConflict {
                key: key.to_string(),
            }
            .into_error())
        }
    }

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

/// What [`Tenants::run_each`] and [`Tenants::run_each_concurrent`] report: each tenant's key and
/// what its work returned, in key order.
///
/// Iterate it for each `(key, result)`, or call [`into_result`](Self::into_result) to fail when
/// any tenant failed, as a scheduled task should.
#[derive(Debug, Default)]
pub struct TenantResults {
    results: Vec<(TenantKey, laravel::Result<()>)>,
    skipped: Vec<(TenantKey, laravel::Error)>,
}

impl TenantResults {
    /// Results gathered elsewhere in the crate, put in key order.
    pub(crate) fn from_results(mut results: Vec<(TenantKey, laravel::Result<()>)>) -> Self {
        results.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        Self {
            results,
            skipped: Vec::new(),
        }
    }

    /// These results with the tenants left out, put in key order.
    pub(crate) fn with_skipped(mut self, mut skipped: Vec<(TenantKey, laravel::Error)>) -> Self {
        skipped.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        self.skipped = skipped;
        self
    }

    /// The tenants left out because they couldn't take requests, each with why, in key order:
    /// from [`Selection::run_each_open`](crate::selection::Selection::run_each_open). They
    /// aren't among the results, and don't fail [`into_result`](Self::into_result).
    pub fn skipped(&self) -> impl Iterator<Item = (&TenantKey, &laravel::Error)> {
        self.skipped.iter().map(|(key, error)| (key, error))
    }

    /// Each tenant's key and result, in key order.
    pub fn iter(&self) -> impl Iterator<Item = &(TenantKey, laravel::Result<()>)> {
        self.results.iter()
    }

    /// How many tenants ran or were tried.
    #[must_use]
    pub fn len(&self) -> usize {
        self.results.len()
    }

    /// Whether there were no tenants.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    /// The tenants whose work succeeded, in key order.
    pub fn succeeded(&self) -> impl Iterator<Item = &TenantKey> {
        self.results
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(key, _)| key)
    }

    /// The tenants that failed, with their errors, in key order.
    pub fn failed(&self) -> impl Iterator<Item = (&TenantKey, &laravel::Error)> {
        self.results
            .iter()
            .filter_map(|(key, result)| result.as_ref().err().map(|error| (key, error)))
    }

    /// `Ok(())` when every tenant succeeded. Otherwise logs each failure, with its tenant, and
    /// returns [`TenancyError::TenantsFailed`] naming the tenants that failed.
    ///
    /// # Errors
    ///
    /// [`TenancyError::TenantsFailed`] when any tenant failed.
    pub fn into_result(self) -> laravel::Result<()> {
        let mut keys = Vec::new();
        for (key, error) in self.failed() {
            tracing::error!(target: "laravel_rust_tenancy", tenant = %key, "{error}");
            keys.push(key.to_string());
        }
        if keys.is_empty() {
            Ok(())
        } else {
            Err(TenancyError::TenantsFailed { keys }.into_error())
        }
    }
}

impl IntoIterator for TenantResults {
    type Item = (TenantKey, laravel::Result<()>);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.results.into_iter()
    }
}

impl<'a> IntoIterator for &'a TenantResults {
    type Item = &'a (TenantKey, laravel::Result<()>);
    type IntoIter = std::slice::Iter<'a, (TenantKey, laravel::Result<()>)>;

    fn into_iter(self) -> Self::IntoIter {
        self.results.iter()
    }
}

impl Tenants {
    /// Run `work` as every tenant, one at a time in key order, inside each tenant's scope, and
    /// return what each returned.
    ///
    /// `work` gets the tenant's key and runs inside [`TenantEntry::run`]: in database-per-tenant
    /// mode the tenant's connection is the default, and tenant-scoped helpers see the tenant. A
    /// tenant whose scope can't be entered (one that isn't ready, say) gets that error, and its
    /// work doesn't run. One tenant's error doesn't stop the others.
    ///
    /// ```no_run
    /// # async fn example(tenants: &laravel_rust_tenancy::Tenants) -> laravel::Result<()> {
    /// use laravel_rust_tenancy::tenancy;
    ///
    /// let results = tenants
    ///     .run_each(std::num::NonZeroUsize::new(100).unwrap(), |key| async move {
    ///         assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
    ///         Ok(())
    ///     })
    ///     .await?;
    /// for (key, result) in results {
    ///     if let Err(error) = result {
    ///         eprintln!("{key}: {error}");
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the first error from reading a chunk of tenants, such as
    /// [`TenancyError::NotEnumerable`]. Tenants' own errors are in the results.
    pub async fn run_each<F, Fut>(
        &self,
        chunk_size: NonZeroUsize,
        mut work: F,
    ) -> laravel::Result<TenantResults>
    where
        F: FnMut(TenantKey) -> Fut,
        Fut: Future<Output = laravel::Result<()>> + Send,
    {
        let mut results = Vec::new();
        let mut walk = self.walk(chunk_size);
        while let Some(chunk) = walk.next_chunk().await? {
            for entry in chunk {
                let key = entry.key().clone();
                let result = entry.run(work(key.clone())).await;
                results.push((key, result));
            }
        }
        Ok(TenantResults::from_results(results))
    }

    /// [`run_each`](Self::run_each), running up to `limit` tenants' work at once.
    ///
    /// The work runs concurrently in the calling task, not on other threads, so each tenant's
    /// scope stays its own: inside `work`, [`tenancy::current_key`] is always that tenant's key.
    /// Tenants are read `chunk_size` at a time as the work needs them. Results come back in key
    /// order, whatever order the work finished in.
    ///
    /// In database-per-tenant mode each running tenant holds a connection to its own database,
    /// so `limit` is also how many tenant databases are open at once. The `tenant` log context
    /// value shows whichever scope wrote it last while tenants run at once: it's a log label
    /// only (see [`tenancy`]). The `tenant` tracing span is each tenant's own.
    ///
    /// # Errors
    ///
    /// As [`run_each`](Self::run_each). After a chunk fails to read, no further tenant starts,
    /// and the error is returned once the running ones finish.
    pub async fn run_each_concurrent<F, Fut>(
        &self,
        chunk_size: NonZeroUsize,
        limit: NonZeroUsize,
        work: F,
    ) -> laravel::Result<TenantResults>
    where
        F: Fn(TenantKey) -> Fut,
        Fut: Future<Output = laravel::Result<()>> + Send,
    {
        use futures_util::StreamExt as _;
        use futures_util::stream::FuturesUnordered;

        let mut walk = self.walk(chunk_size);
        let mut pending = std::collections::VecDeque::new();
        let mut running = FuturesUnordered::new();
        let mut results = Vec::new();
        let mut walk_error = None;
        let mut exhausted = false;
        loop {
            // Start tenants up to the limit, reading the next chunk when it's needed.
            while running.len() < limit.get() && walk_error.is_none() {
                if let Some(entry) = pending.pop_front() {
                    running.push(run_one(entry, &work));
                    continue;
                }
                if exhausted {
                    break;
                }
                match walk.next_chunk().await {
                    Ok(Some(chunk)) => pending.extend(chunk),
                    Ok(None) => exhausted = true,
                    Err(error) => walk_error = Some(error),
                }
            }
            match running.next().await {
                Some(result) => results.push(result),
                None => break,
            }
        }
        if let Some(error) = walk_error {
            return Err(error);
        }
        Ok(TenantResults::from_results(results))
    }
}

/// Run `work` as `entry`, for [`Tenants::run_each_concurrent`].
async fn run_one<F, Fut>(entry: TenantEntry, work: &F) -> (TenantKey, laravel::Result<()>)
where
    F: Fn(TenantKey) -> Fut,
    Fut: Future<Output = laravel::Result<()>> + Send,
{
    let key = entry.key().clone();
    let result = entry.run(work(key.clone())).await;
    (key, result)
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
