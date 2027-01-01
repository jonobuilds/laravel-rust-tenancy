//! Where a tenant's database is: the server it's on and the name it has there.
//!
//! A tenant's own type says both ([`Tenant::database_server`](crate::Tenant::database_server) and
//! [`Tenant::database_name`](crate::Tenant::database_name)), but most of the package works from a
//! key. So every operation for a tenant runs in its **placement scope**, which is the
//! [server scope](crate::servers) and the tenant's name for its database. Inside it, the name
//! derived for that key is the tenant's own; for any other key it's the default one.

use std::future::Future;
use std::sync::Arc;

use crate::{TenancyConfig, TenancyError, Tenant, TenantKey};

/// Where one tenant's database is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    key: TenantKey,
    server: Option<String>,
    database: Option<String>,
    /// Whether the tenant stores its database's identity.
    tracked: bool,
}

tokio::task_local! {
    static PLACE: Option<Arc<Placement>>;
}

impl Placement {
    /// Where `tenant`, whose key is `key`, says its database is.
    pub(crate) fn of<T: Tenant>(tenant: &T, key: &TenantKey) -> Self {
        Self {
            key: key.clone(),
            server: tenant.database_server(),
            database: tenant.database_name(),
            tracked: tenant.database_identity().is_tracked(),
        }
    }

    /// The default name on the default server, for a key that no tenant may have.
    pub(crate) fn standard(key: &TenantKey) -> Self {
        Self {
            key: key.clone(),
            server: None,
            database: None,
            tracked: false,
        }
    }

    pub(crate) fn server(&self) -> Option<&str> {
        self.server.as_deref()
    }

    /// Whether the tenant names its database itself.
    pub(crate) const fn is_named(&self) -> bool {
        self.database.is_some()
    }

    /// Whether entering it changes nothing outside any placement scope.
    pub(crate) const fn is_standard(&self) -> bool {
        self.server.is_none() && self.database.is_none()
    }

    /// The name the tenant gives its database, when it gives one and may use it.
    ///
    /// It's `database_prefix` and then what a key may hold, so every guard on the prefix, and every
    /// name the package makes for itself, holds for it as for a default name. Only a tenant that
    /// stores its database's identity may choose one: names can be given twice, or be another
    /// key's default, and the identity is what tells whose the database is.
    fn checked(&self, config: &TenancyConfig, limit: usize) -> laravel::Result<Option<String>> {
        let Some(name) = &self.database else {
            return Ok(None);
        };
        let refuse = |reason: &str| {
            Err(TenancyError::TenantDatabaseName {
                key: self.key.to_string(),
                name: name.chars().take(128).collect(),
                reason: reason.to_owned(),
            }
            .into_error())
        };
        let Some(rest) = name.strip_prefix(config.database_prefix.as_str()) else {
            return refuse(&format!(
                "it doesn't start with `database_prefix`, `{}`",
                config.database_prefix
            ));
        };
        if name.len() > limit {
            return refuse(&format!("it's over {limit} characters"));
        }
        if !TenantKey::is_valid(rest) {
            return refuse(
                "after the prefix it must be 1 to 64 lowercase letters, digits, `_` or `-`",
            );
        }
        if !self.tracked {
            return refuse(
                "only a tenant that stores its database's identity (`Tenant::database_identity`) \
                 may name its database, since the identity is what shows the database is its own",
            );
        }
        Ok(Some(name.clone()))
    }
}

/// The current placement, when it's for `key`.
fn current_for(key: &TenantKey) -> Option<Arc<Placement>> {
    PLACE
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .filter(|place| place.key == *key)
}

/// Whether the current task is in a placement scope.
pub(crate) fn is_set() -> bool {
    PLACE.try_with(Option::is_some).unwrap_or(false)
}

/// The name `key`'s tenant gives its database, inside that tenant's scope.
pub(crate) fn chosen_name(
    config: &TenancyConfig,
    key: &TenantKey,
    limit: usize,
) -> laravel::Result<Option<String>> {
    current_for(key).map_or(Ok(None), |place| place.checked(config, limit))
}

/// What the database of the tenant at `place` is called.
pub(crate) fn database_name(config: &TenancyConfig, place: &Placement) -> laravel::Result<String> {
    PLACE.sync_scope(Some(Arc::new(place.clone())), || {
        crate::driver::database_name(config, &place.key)
    })
}

/// Run `future` where `place` says.
///
/// # Errors
///
/// As [`servers::scoped`](crate::servers::scoped).
pub(crate) async fn scoped<F: Future>(place: &Placement, future: F) -> laravel::Result<F::Output> {
    crate::servers::scoped(
        place.server(),
        PLACE.scope(Some(Arc::new(place.clone())), future),
    )
    .await
}

/// Whose database each tenant-chosen name is, over every tenant: for the checks that go from a
/// database to its tenant. It reads every tenant's row.
pub(crate) async fn chosen_names(
    tenants: &crate::Tenants,
) -> laravel::Result<std::collections::HashMap<String, TenantKey>> {
    let mut names = std::collections::HashMap::new();
    let limit = std::num::NonZeroUsize::new(500).unwrap_or(std::num::NonZeroUsize::MIN);
    let mut after = None;
    loop {
        let chunk = tenants.chunk(after.as_ref(), limit).await?;
        let Some(last) = chunk.last() else {
            return Ok(names);
        };
        after = Some(last.key().clone());
        for tenant in &chunk {
            if let Some(name) = &tenant.placement().database {
                names.insert(name.clone(), tenant.key().clone());
            }
        }
    }
}
