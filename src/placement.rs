//! Where a tenant's database is: the server it's on and the name it has there.
//!
//! A tenant's own type says both ([`Tenant::database_server`](crate::Tenant::database_server) and
//! [`Tenant::database_name`](crate::Tenant::database_name)), but most of the package works from a
//! key. So every operation for a tenant runs in its **placement scope**, which is the
//! [server scope](crate::servers) and the tenant's name for its database. Inside it, the name
//! derived for that key is the tenant's own; for any other key it's the default one.

use std::future::Future;
use std::sync::Arc;

use crate::{Isolation, TenancyConfig, TenancyError, Tenant, TenantKey};

/// Where one tenant's database is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    key: TenantKey,
    server: Option<String>,
    database: Option<String>,
    /// Whether the tenant stores its database's identity.
    tracked: bool,
    /// Whether it's a schema in the central database.
    schema: bool,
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
            schema: tenant.isolation() == Isolation::Schema,
        }
    }

    /// The default name on the default server, for a key that no tenant may have.
    pub(crate) fn standard(key: &TenantKey) -> Self {
        Self {
            key: key.clone(),
            server: None,
            database: None,
            tracked: false,
            schema: false,
        }
    }

    /// The default name as a schema, for a key that no tenant may have.
    pub(crate) fn standard_schema(key: &TenantKey) -> Self {
        Self {
            tracked: true,
            schema: true,
            ..Self::standard(key)
        }
    }

    /// Whether the tenant has a schema rather than a database.
    pub(crate) const fn is_schema(&self) -> bool {
        self.schema
    }

    /// What the tenant's database or schema is called, before any check.
    fn name(&self, config: &TenancyConfig) -> String {
        self.database
            .clone()
            .unwrap_or_else(|| format!("{}{}", config.database_prefix, self.key))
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
        self.server.is_none() && self.database.is_none() && !self.schema
    }

    /// The name the tenant gives its database, when it gives one and may use it.
    ///
    /// It's `database_prefix` and then what a key may hold, so every guard on the prefix, and every
    /// name the package makes for itself, holds for it as for a default name. Only a tenant that
    /// stores its database's identity may choose one: names can be given twice, or be another
    /// key's default, and the identity is what tells whose the database is.
    fn checked(&self, config: &TenancyConfig, limit: usize) -> laravel::Result<Option<String>> {
        if self.schema {
            let name = self.name(config);
            crate::schemas::check(
                config,
                &self.key,
                &name,
                self.tracked,
                self.server.is_some(),
            )?;
        }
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

/// Whether the current placement is a schema.
pub(crate) fn in_schema() -> bool {
    PLACE
        .try_with(|place| place.as_ref().is_some_and(|place| place.schema))
        .unwrap_or(false)
}

/// The current placement's schema, when it's one.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
pub(crate) fn schema_name(config: &TenancyConfig) -> Option<String> {
    let place = PLACE.try_with(Clone::clone).ok().flatten()?;
    place.schema.then(|| place.name(config))
}

/// The central database, when `name` is the current placement's schema in it.
pub(crate) fn schema_home(config: &TenancyConfig, name: &str) -> laravel::Result<Option<String>> {
    let place = PLACE.try_with(Clone::clone).ok().flatten();
    match place.filter(|place| place.schema && place.name(config) == name) {
        Some(place) => crate::schemas::central(config, &place.key).map(Some),
        None => Ok(None),
    }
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

/// Where tenants that aren't at the default place are, for the checks that go from a database or a
/// role to its tenant.
#[derive(Default)]
pub(crate) struct Places {
    /// Whose database each tenant-chosen name is.
    pub(crate) databases: std::collections::HashMap<String, TenantKey>,
    /// Whose schema each tenant-chosen name is.
    pub(crate) schemas: std::collections::HashMap<String, TenantKey>,
    /// The tenants with a schema.
    pub(crate) in_schemas: std::collections::HashSet<TenantKey>,
}

/// Run `future` as if the current tenant had a database where it has a schema, or the other way
/// round; `None` where a tenant can't have the other, on a registered server.
pub(crate) async fn in_other_form<F: Future>(future: F) -> Option<F::Output> {
    let place = PLACE.try_with(Clone::clone).ok().flatten()?;
    if place.server.is_some() {
        return None;
    }
    let other = Placement {
        schema: !place.schema,
        ..(*place).clone()
    };
    Some(PLACE.scope(Some(Arc::new(other)), future).await)
}

/// Whether the current placement is anything but the default name for a database.
pub(crate) fn is_chosen() -> bool {
    PLACE
        .try_with(|place| {
            place
                .as_ref()
                .is_some_and(|place| place.schema || place.database.is_some())
        })
        .unwrap_or(false)
}

/// Whether `error` says that the application's finder can't list its tenants.
fn cannot_enumerate(error: &laravel::Error) -> bool {
    matches!(
        error.downcast_ref::<TenancyError>(),
        Some(TenancyError::NotEnumerable)
    )
}

/// Before a tenant that isn't at the default place is connected, or anything made for it: the finder
/// must be able to list tenants, or `tenants:doctor` and `tenants:drop-database --orphan` couldn't
/// tell whose it is, and would take it for an orphan.
pub(crate) async fn require_listed(
    tenants: &crate::Tenants,
    key: &TenantKey,
) -> laravel::Result<()> {
    if !is_chosen() {
        return Ok(());
    }
    match tenants.chunk(None, std::num::NonZeroUsize::MIN).await {
        Err(error) if cannot_enumerate(&error) => Err(error.context(format!(
            "tenant `{key}` names its database or has a schema, so the finder must implement \
             `TenantFinder::chunk`: without it, nothing can tell whose the database is"
        ))),
        _ => Ok(()),
    }
}

/// [`require_listed`] with the application's own [`Tenants`](crate::Tenants), if it has one.
pub(crate) async fn require_traceable(key: &TenantKey) -> laravel::Result<()> {
    if !is_chosen() {
        return Ok(());
    }
    match laravel::resolve::<crate::Tenants>().await {
        Ok(tenants) => Box::pin(require_listed(&tenants, key)).await,
        // Without it no command looks for orphans.
        Err(_) => Ok(()),
    }
}

/// Every tenant's [`Places`]. It reads every tenant's row. Empty when the finder can't list
/// tenants, and then none is anywhere but at the default place ([`require_listed`]).
pub(crate) async fn places(tenants: &crate::Tenants) -> laravel::Result<Places> {
    let mut places = Places::default();
    let limit = std::num::NonZeroUsize::new(500).unwrap_or(std::num::NonZeroUsize::MIN);
    let mut after = None;
    loop {
        let chunk = match tenants.chunk(after.as_ref(), limit).await {
            Err(error) if cannot_enumerate(&error) => return Ok(places),
            chunk => chunk?,
        };
        let Some(last) = chunk.last() else {
            return Ok(places);
        };
        after = Some(last.key().clone());
        for tenant in &chunk {
            let place = tenant.placement();
            if place.schema {
                places.in_schemas.insert(tenant.key().clone());
            }
            if let Some(name) = &place.database {
                let names = if place.schema {
                    &mut places.schemas
                } else {
                    &mut places.databases
                };
                names.insert(name.clone(), tenant.key().clone());
            }
        }
    }
}
