//! Choosing tenants on the command line: `--tenant`, `--skip-tenant` and `--chunk`, for the
//! package's commands and the application's own.
//!
//! Flatten [`Selection`] into a command to give it the options `tenants:migrate` has:
//!
//! ```no_run
//! use laravel::console::{Console, clap, command};
//! use laravel::container::Inject;
//! use laravel_rust_tenancy::{Tenants, selection::Selection, tenancy};
//!
//! /// Send each tenant its weekly report.
//! #[derive(clap::Parser)]
//! #[command(name = "reports:send")]
//! struct SendReports {
//!     #[command(flatten)]
//!     selection: Selection,
//! }
//!
//! #[command]
//! impl SendReports {
//!     async fn handle(self, tenants: Inject<Tenants>, console: &mut Console) -> laravel::Result<u8> {
//!         let results = self
//!             .selection
//!             .run_each_open(&tenants, |key| async move {
//!                 // Runs in the tenant's scope.
//!                 assert_eq!(tenancy::current_key().as_deref(), Some(key.as_str()));
//!                 Ok(())
//!             })
//!             .await?;
//!         for (key, reason) in results.skipped() {
//!             console.line(format!("{key}: skipped: {reason}"));
//!         }
//!         results.into_result()?;
//!         Ok(0)
//!     }
//! }
//! ```

use std::collections::BTreeSet;
use std::num::NonZeroUsize;

use laravel::console::clap;

use crate::{TenancyError, TenantEntry, TenantKey, TenantResults, Tenants};

/// The options every command that walks tenants shares. See [the module](self).
///
/// `--tenant=KEY` picks a tenant and `--skip-tenant=KEY` leaves one out; either can be repeated,
/// and they can't be combined. With neither, every tenant is selected.
///
/// **A key the finder doesn't know is an error before any tenant is touched**, for
/// `--skip-tenant` too: a misspelt key never runs the command for the tenant it was meant to
/// leave out.
#[derive(Debug, Clone, clap::Args)]
pub struct Selection {
    /// Only this tenant, by key. Repeat it for several. Every tenant without it.
    #[arg(id = "tenancy_tenant", long = "tenant", value_name = "KEY")]
    tenants: Vec<String>,
    /// Leave this tenant out, by key. Repeat it for several.
    #[arg(
        id = "tenancy_skip_tenant",
        long = "skip-tenant",
        value_name = "KEY",
        conflicts_with = "tenancy_tenant"
    )]
    skip: Vec<String>,
    /// How many tenants to read at a time.
    #[arg(
        id = "tenancy_chunk",
        long = "chunk",
        value_name = "COUNT",
        default_value = "100"
    )]
    chunk: NonZeroUsize,
}

impl Selection {
    /// Every tenant, as with no option given.
    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    pub(crate) fn everyone() -> Self {
        Self {
            tenants: Vec::new(),
            skip: Vec::new(),
            chunk: const { NonZeroUsize::new(100).unwrap() },
        }
    }

    /// Run `work` as each selected tenant, one at a time, inside its scope, as
    /// [`Tenants::run_each`] does for every tenant. One tenant's error doesn't stop the others.
    ///
    /// # Errors
    ///
    /// [`TenancyError::TenantNotFound`] when a named tenant doesn't exist, before any tenant's
    /// work runs, and the first error from reading a chunk of tenants. Tenants' own errors are in
    /// the results.
    pub async fn run_each<F, Fut>(
        &self,
        tenants: &Tenants,
        mut work: F,
    ) -> laravel::Result<TenantResults>
    where
        F: FnMut(TenantKey) -> Fut,
        Fut: Future<Output = laravel::Result<()>> + Send,
    {
        let mut results = Vec::new();
        let mut targets = Targets::new(tenants, self).await?;
        while let Some(chunk) = targets.next_chunk().await? {
            for entry in chunk {
                let key = entry.key().clone();
                let result = entry.run(work(key.clone())).await;
                results.push((key, result));
            }
        }
        Ok(TenantResults::from_results(results))
    }

    /// [`run_each`](Self::run_each) for the tenants that can take requests now: a tenant that
    /// isn't ready, or is down for [maintenance](crate::maintenance), is left out, and listed by
    /// [`TenantResults::skipped`] with why. For scheduled work such as a weekly email.
    ///
    /// The state is read when the tenant's turn comes. It isn't held: a tenant can be taken down
    /// while its work runs.
    ///
    /// # Errors
    ///
    /// As [`run_each`](Self::run_each).
    pub async fn run_each_open<F, Fut>(
        &self,
        tenants: &Tenants,
        mut work: F,
    ) -> laravel::Result<TenantResults>
    where
        F: FnMut(TenantKey) -> Fut,
        Fut: Future<Output = laravel::Result<()>> + Send,
    {
        let mut results = Vec::new();
        let mut skipped = Vec::new();
        let mut targets = Targets::new(tenants, self).await?;
        while let Some(chunk) = targets.next_chunk().await? {
            for entry in chunk {
                let key = entry.key().clone();
                // Whether the tenant was open: an error after that is the work's own, even one
                // that says some other tenant isn't ready.
                let mut open = false;
                let running = work(key.clone());
                let result = entry
                    .run(async {
                        crate::maintenance::refuse_if_down().await?;
                        open = true;
                        running.await
                    })
                    .await;
                match result {
                    Err(error) if !open && closed(&error) => skipped.push((key, error)),
                    result => results.push((key, result)),
                }
            }
        }
        Ok(TenantResults::from_results(results).with_skipped(skipped))
    }

    /// The tenants named with `--tenant`, as typed.
    pub(crate) fn named(&self) -> &[String] {
        &self.tenants
    }

    /// Whether the command was given tenants to pick.
    pub(crate) const fn picks(&self) -> bool {
        !self.tenants.is_empty()
    }

    /// Whether the command was given tenants to leave out.
    pub(crate) const fn skips(&self) -> bool {
        !self.skip.is_empty()
    }

    /// The tenants to leave out, each checked to exist.
    async fn left_out(&self, tenants: &Tenants) -> laravel::Result<BTreeSet<TenantKey>> {
        let mut skip = BTreeSet::new();
        for key in &self.skip {
            let key = TenantKey::parse(key)?;
            find(tenants, &key).await?;
            skip.insert(key);
        }
        Ok(skip)
    }
}

/// Whether `error` says the tenant can't take requests now.
fn closed(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(TenancyError::TenantNotReady { .. } | TenancyError::TenantInMaintenance { .. })
    )
}

/// The tenant `key`, or [`TenancyError::TenantNotFound`] naming it.
async fn find(tenants: &Tenants, key: &TenantKey) -> laravel::Result<TenantEntry> {
    tenants.find(key).await?.ok_or_else(|| {
        TenancyError::TenantNotFound
            .into_error()
            .context(format!("tenant `{key}`"))
    })
}

/// Visits the selected tenants one chunk at a time.
pub(crate) enum Targets<'a> {
    /// The tenants picked by key, until they've been returned.
    Picked(Vec<TenantEntry>),
    /// Every tenant but those skipped.
    All {
        walk: crate::TenantWalk<'a>,
        skip: BTreeSet<TenantKey>,
    },
}

impl<'a> Targets<'a> {
    /// The tenants `selection` picks. Every key it names is checked first.
    pub(crate) async fn new(
        tenants: &'a Tenants,
        selection: &Selection,
    ) -> laravel::Result<Targets<'a>> {
        if !selection.picks() {
            return Ok(Self::All {
                skip: selection.left_out(tenants).await?,
                walk: tenants.walk(selection.chunk),
            });
        }
        let mut seen = BTreeSet::new();
        let mut picked = Vec::new();
        for key in &selection.tenants {
            let key = TenantKey::parse(key)?;
            if seen.insert(key.clone()) {
                picked.push(find(tenants, &key).await?);
            }
        }
        Ok(Self::Picked(picked))
    }

    /// The next non-empty chunk, or `None` once every selected tenant has been returned.
    pub(crate) async fn next_chunk(&mut self) -> laravel::Result<Option<Vec<TenantEntry>>> {
        match self {
            Self::Picked(picked) if picked.is_empty() => Ok(None),
            Self::Picked(picked) => Ok(Some(std::mem::take(picked))),
            Self::All { walk, skip } => {
                while let Some(mut chunk) = walk.next_chunk().await? {
                    chunk.retain(|entry| !skip.contains(entry.key()));
                    if !chunk.is_empty() {
                        return Ok(Some(chunk));
                    }
                }
                Ok(None)
            }
        }
    }
}
