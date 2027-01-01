//! Finding which tenant a request is for.
//!
//! A [`TenantResolver`] reads a tenant key from a request, and a [`TenantFinder`] supplied by the
//! application loads the tenant for that key.
//! [`InitializeTenancy`](crate::middleware::InitializeTenancy) uses both.

use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroUsize;

use laravel::http::Request;

use crate::config::with_config;
pub use crate::remembered::{Remembered, forget, remember};
use crate::{HostSource, TenancyError, Tenant, TenantKey};

/// A host in the one form every resolver and central-domain check compares: ASCII lowercase,
/// without a port, and without the trailing dot that DNS allows (`example.com.` is
/// `example.com`).
///
/// ```
/// use laravel_rust_tenancy::resolvers::normalize_host;
///
/// assert_eq!(normalize_host("Acme.Example.COM."), "acme.example.com");
/// assert_eq!(normalize_host("example.com:8080"), "example.com");
/// assert_eq!(normalize_host("[::1]:8080"), "[::1]");
/// assert_eq!(normalize_host("example.com.:443"), "example.com");
/// ```
#[must_use]
pub fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let without_port = if host.starts_with('[') {
        // An IPv6 literal: the port, if any, follows the closing bracket.
        host.find(']').map_or(host, |end| &host[..=end])
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
            _ => host,
        }
    };
    without_port
        .strip_suffix('.')
        .unwrap_or(without_port)
        .to_ascii_lowercase()
}

/// The host that chooses the tenant and decides whether `request` is central, as every
/// resolver and central-domain check in the package reads it, normalised by [`normalize_host`].
///
/// By default ([`HostSource::Host`]) it is the `Host` header, or the URI's authority when there
/// is none (HTTP/2), and `X-Forwarded-Host` is ignored even when a proxy is trusted. With
/// [`HostSource::ForwardedHost`] it is the framework's `Request::host()`, which follows a trusted
/// proxy's `X-Forwarded-Host`. A host that isn't a valid host name, IP literal and port reads as
/// the empty string, which no tenant and no central domain matches.
///
/// Use it in a custom resolver that reads the host.
///
/// # Errors
///
/// [`TenancyError::AmbiguousHost`] (`400`) when the request has more than one `Host` header, or,
/// with [`HostSource::ForwardedHost`], more than one `X-Forwarded-Host` value.
pub fn request_host(request: &Request) -> laravel::Result<String> {
    let source = laravel::config()
        .get::<crate::TenancyConfig>()
        .map_or(HostSource::Host, |config| config.host_source);

    host_from_headers(
        request.headers(),
        request
            .uri()
            .authority()
            .map(laravel::axum::http::uri::Authority::as_str),
        source,
        || request.host(),
    )
}

fn host_from_headers(
    headers: &laravel::http::HeaderMap,
    authority: Option<&str>,
    source: HostSource,
    framework_host: impl FnOnce() -> String,
) -> laravel::Result<String> {
    use laravel::http::header::HOST;

    if source == HostSource::ForwardedHost {
        let mut values = headers.get_all("x-forwarded-host").iter();
        let first = values.next();
        if values.next().is_some() || first.is_some_and(|value| value.as_bytes().contains(&b',')) {
            return Err(TenancyError::AmbiguousHost {
                header: "X-Forwarded-Host",
            }
            .into_error());
        }

        return Ok(normalize_host(&framework_host()));
    }

    let mut hosts = headers.get_all(HOST).iter();
    let header = hosts.next();
    if hosts.next().is_some() {
        return Err(TenancyError::AmbiguousHost { header: "Host" }.into_error());
    }
    let host = match header {
        Some(value) => value.to_str().ok(),
        None => authority,
    };

    Ok(host
        .filter(|host| is_valid_host(host))
        .map_or_default(normalize_host))
}

/// A host name or IP literal, with an optional port: nothing a URL could read differently, such
/// as `user@host` or a path.
fn is_valid_host(value: &str) -> bool {
    let (name, port) = match value.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, port)) if ip.parse::<std::net::Ipv6Addr>().is_ok() => (None, port),
            _ => return false,
        },
        None => match value.rfind(':') {
            Some(colon) => (Some(&value[..colon]), &value[colon..]),
            None => (Some(value), ""),
        },
    };
    let port_ok = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        });
    let name_ok = name.is_none_or(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    });

    port_ok && name_ok
}

/// Reads a tenant key from a request.
///
/// Return `Ok(None)` when the request names no tenant. Keys that fail [`TenantKey`] validation
/// are treated as unresolved, so a resolver may return whatever the request contains.
///
/// ```
/// use laravel::http::Request;
/// use laravel_rust_tenancy::resolvers::TenantResolver;
///
/// /// Reads the tenant from an `X-Team` request header.
/// struct TeamHeader;
///
/// impl TenantResolver for TeamHeader {
///     async fn resolve(&self, request: &Request) -> laravel::Result<Option<String>> {
///         Ok(request.header("X-Team").map(str::to_owned))
///     }
/// }
/// ```
pub trait TenantResolver: Send + Sync + 'static {
    /// Read the request's tenant key, if it has one.
    ///
    /// # Errors
    ///
    /// An error fails the request with that error.
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send;
}

/// Loads a tenant by its key. The application supplies one.
///
/// Implement it on a type, or wrap an async closure with [`find_with`].
///
/// ```
/// use laravel_rust_tenancy::resolvers::TenantFinder;
/// use laravel_rust_tenancy::{Tenant, TenantKey};
///
/// #[derive(Clone)]
/// struct Team { slug: String }
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.slug.clone() }
/// }
///
/// struct Teams;
///
/// impl TenantFinder for Teams {
///     type Tenant = Team;
///
///     async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Team>> {
///         Ok((key.as_str() == "acme").then(|| Team { slug: "acme".into() }))
///     }
/// }
/// ```
pub trait TenantFinder: Send + Sync + 'static {
    /// The application's tenant type.
    type Tenant: Tenant;

    /// Load the tenant with `key`, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// An error fails the request with that error.
    fn find(
        &self,
        key: &TenantKey,
    ) -> impl Future<Output = laravel::Result<Option<Self::Tenant>>> + Send;

    /// [`find`](Self::find) for a request, which [`remember`] answers from memory. The package's
    /// middleware calls it; everything else calls `find`.
    #[doc(hidden)]
    fn __find_for_request(
        &self,
        key: &TenantKey,
    ) -> impl Future<Output = laravel::Result<Option<Self::Tenant>>> + Send {
        self.find(key)
    }

    /// Up to `limit` tenants whose keys sort after `after`, in ascending key order. `None`
    /// starts from the first tenant. Fewer than `limit` tenants means there are no more.
    ///
    /// Console commands walk every tenant with this method one chunk at a time, so an
    /// application never loads all its tenants at once. Implement it as a keyset query, such as
    /// `WHERE key > $1 ORDER BY key LIMIT $2`. The package checks that each chunk is in
    /// ascending key order after `after`, and fails otherwise rather than loop.
    ///
    /// The default implementation fails with [`TenancyError::NotEnumerable`].
    ///
    /// # Errors
    ///
    /// Returns an error when the tenants can't be read.
    fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> impl Future<Output = laravel::Result<Vec<Self::Tenant>>> + Send {
        let _ = (after, limit);
        std::future::ready(Err(TenancyError::NotEnumerable.into_error()))
    }

    /// Store `identity` on the row of the tenant `key` as its database identity, or clear it
    /// with `None`, **only if the row still holds `expected`**: a compare-and-set.
    ///
    /// # The contract
    ///
    /// - Write in **one conditional statement**: `UPDATE … SET identity = $new WHERE key = $key
    ///   AND identity = $expected` (or `AND identity IS NULL` when `expected` is `None`). Never
    ///   read the row and then write it: two provisioning runs for one tenant can interleave
    ///   between the two, and the later write would leave the row holding an identity no
    ///   database carries.
    /// - Compare `expected` with the column **byte for byte**: `COLLATE "C"` on PostgreSQL,
    ///   `CAST(… AS BINARY)` on MySQL. A case-insensitive comparison would match another
    ///   identity.
    /// - Return [`IdentityWrite::Written`] when the statement changed the row, and
    ///   [`IdentityWrite::Conflict`] when it matched no row (the row holds something else, or is
    ///   gone). Don't retry or overwrite on a conflict: the package decides.
    ///
    /// The package never asks to write the value the row already expects, so "changed one row"
    /// and "matched one row" are the same on every driver.
    ///
    /// After [`Written`](IdentityWrite::Written), the package loads the tenant again with
    /// [`find`](Self::find) and checks, in Rust and byte for byte, that
    /// [`Tenant::database_identity`] now returns the new value; it fails otherwise. After
    /// [`Conflict`](IdentityWrite::Conflict) provisioning stops before creating anything, with
    /// [`TenancyError::IdentityConflict`]: another run got there first, and a retry continues
    /// the database that run creates.
    ///
    /// The package calls it on the central connection: provisioning, before a new database is
    /// created (`expected` is what the tenant was loaded with); deprovisioning, with `None`,
    /// before the database is dropped; and `tenants:record-identity`.
    ///
    /// The default returns [`IdentityWrite::Ignored`] and writes nothing, for applications that
    /// don't track identities or store the one in
    /// [`ProvisionReport::identity`](crate::provisioning::ProvisionReport::identity)
    /// themselves; those get no protection from concurrent provisioning runs.
    /// [`tenant_finder!`](crate::tenant_finder) implements the contract when given an identity
    /// column, and so does the built-in [`TenantRecords`](crate::default_tenant::TenantRecords).
    ///
    /// ```no_run
    /// use laravel::db::{self, col};
    /// use laravel_rust_tenancy::TenantKey;
    /// use laravel_rust_tenancy::resolvers::IdentityWrite;
    ///
    /// // In `impl TenantFinder for Shops`, for a `shops` table keyed by `slug`, on PostgreSQL:
    /// async fn store_database_identity(
    ///     key: &TenantKey,
    ///     expected: Option<&str>,
    ///     identity: Option<String>,
    /// ) -> laravel::Result<IdentityWrite> {
    ///     let holds = match expected {
    ///         Some(expected) => {
    ///             let expected = expected.to_owned();
    ///             db::raw!("database_identity COLLATE \"C\" = {expected}")
    ///         }
    ///         None => db::raw!("database_identity IS NULL"),
    ///     };
    ///     let changed = db::table("shops")
    ///         .filter(col("slug").eq(key.as_str().to_owned()))
    ///         .filter(holds)
    ///         .update(db::values! { database_identity: identity })
    ///         .await?;
    ///     Ok(IdentityWrite::from_rows(changed))
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the row can't be written. Provisioning stops before creating the
    /// database, and deprovisioning before dropping anything.
    fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> impl Future<Output = laravel::Result<IdentityWrite>> + Send {
        let _ = (key, expected, identity);
        std::future::ready(Ok(IdentityWrite::Ignored))
    }
}

/// What [`TenantFinder::store_database_identity`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityWrite {
    /// The row held the expected identity, and now holds the new one.
    Written,
    /// The row didn't hold the expected identity (or is gone), and wasn't changed.
    Conflict,
    /// The finder doesn't store identities: the default.
    Ignored,
}

impl IdentityWrite {
    /// From the number of rows a conditional `UPDATE` changed: one is
    /// [`Written`](Self::Written), none is [`Conflict`](Self::Conflict). More than one is a
    /// conflict too: a key must name one row.
    ///
    /// ```
    /// use laravel_rust_tenancy::resolvers::IdentityWrite;
    ///
    /// assert_eq!(IdentityWrite::from_rows(1), IdentityWrite::Written);
    /// assert_eq!(IdentityWrite::from_rows(0), IdentityWrite::Conflict);
    /// ```
    #[must_use]
    pub const fn from_rows(rows: u64) -> Self {
        if rows == 1 {
            Self::Written
        } else {
            Self::Conflict
        }
    }
}

/// Generate a [`TenantFinder`] for a model whose tenant key is in one column, with the `find` and
/// keyset `chunk` methods an application would otherwise write by hand.
///
/// `tenant_finder!(Teams, Team, slug)` defines a unit struct `Teams` (prefix it with `pub` or
/// another visibility, and doc comments, as for any struct) whose finder looks `Team` up by its
/// `slug` column, and walks teams in `slug` order. The walk compares and orders keys by their
/// bytes (`COLLATE "C"` on PostgreSQL, `CAST(… AS BINARY)` on MySQL), whatever the column's
/// collation, so keys that differ only in `-` and `_` walk in one order. Declare the column with
/// a binary collation too (`C` on PostgreSQL, `utf8mb4_bin` on MySQL), so the unique index agrees
/// with the walk and can serve it. The model must implement
/// [`Tenant`](crate::Tenant) with that column as its key. Implement the trait by hand for
/// anything else, such as a key spread over several columns or a soft-deleted row.
///
/// Add `identity = column` to have the finder store database identities in that nullable text
/// column ([`TenantFinder::store_database_identity`]); the model's
/// [`Tenant::database_identity`](crate::Tenant::database_identity) then returns
/// `StoredIdentity::from_column` of it. See the documentation's "Database identity" page.
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_rust_tenancy::{StoredIdentity, Tenant, tenant_finder};
///
/// #[model]
/// pub struct Shop {
///     pub id: i64,
///     pub slug: String,
///     pub database_identity: Option<String>,
/// }
///
/// impl Tenant for Shop {
///     fn tenant_key(&self) -> String { self.slug.clone() }
///     fn database_identity(&self) -> StoredIdentity {
///         StoredIdentity::from_column(self.database_identity.clone())
///     }
/// }
///
/// tenant_finder!(
///     /// Finds shops by slug, and stores their database identities.
///     pub Shops, Shop, slug, identity = database_identity
/// );
/// ```
///
/// ```no_run
/// use laravel::model::model;
/// use laravel_rust_tenancy::{Tenant, tenant_finder};
///
/// #[model]
/// pub struct Team {
///     pub id: i64,
///     pub slug: String,
/// }
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.slug.clone() }
/// }
///
/// tenant_finder!(
///     /// Finds teams by slug.
///     pub Teams, Team, slug
/// );
/// ```
#[macro_export]
macro_rules! tenant_finder {
    (@finder $(#[$meta:meta])* $vis:vis $finder:ident, $model:ty, $column:ident, { $($store:tt)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, Default)]
        $vis struct $finder;

        impl $crate::resolvers::TenantFinder for $finder {
            type Tenant = $model;

            async fn find(
                &self,
                key: &$crate::TenantKey,
            ) -> ::laravel::Result<::std::option::Option<$model>> {
                <$model>::query()
                    .filter(
                        ::laravel::db::col(::std::stringify!($column))
                            .eq(::std::borrow::ToOwned::to_owned(key.as_str())),
                    )
                    .first()
                    .await
            }

            async fn chunk(
                &self,
                after: ::std::option::Option<&$crate::TenantKey>,
                limit: ::std::num::NonZeroUsize,
            ) -> ::laravel::Result<::std::vec::Vec<$model>> {
                let after = after.map_or_else(::std::string::String::new, |key| {
                    ::std::borrow::ToOwned::to_owned(key.as_str())
                });
                // Compared and ordered by bytes, as the package checks each chunk: a linguistic
                // collation orders `-` and `_` differently from their bytes.
                let column = $crate::resolvers::__byte_ordered(::std::stringify!($column))?;
                <$model>::query()
                    .filter(::laravel::db::Expr::from(::std::clone::Clone::clone(&column)).gt(after))
                    .order_by(column)
                    .limit(::std::convert::TryFrom::try_from(limit.get()).unwrap_or(u64::MAX))
                    .get()
                    .await
            }

            $($store)*
        }
    };
    ($(#[$meta:meta])* $vis:vis $finder:ident, $model:ty, $column:ident $(,)?) => {
        $crate::tenant_finder!(@finder $(#[$meta])* $vis $finder, $model, $column, {});
    };
    (
        $(#[$meta:meta])* $vis:vis $finder:ident, $model:ty, $column:ident,
        identity = $identity:ident $(,)?
    ) => {
        $crate::tenant_finder!(@finder $(#[$meta])* $vis $finder, $model, $column, {
            async fn store_database_identity(
                &self,
                key: &$crate::TenantKey,
                expected: ::std::option::Option<&str>,
                identity: ::std::option::Option<::std::string::String>,
            ) -> ::laravel::Result<$crate::resolvers::IdentityWrite> {
                // A compare-and-set in one statement, comparing bytes whatever the column's
                // collation; the package checks the row again in Rust afterwards.
                let holds = $crate::resolvers::__identity_is(
                    ::std::stringify!($identity),
                    expected,
                )?;
                <$model>::query()
                    .filter(
                        ::laravel::db::col(::std::stringify!($column))
                            .eq(::std::borrow::ToOwned::to_owned(key.as_str())),
                    )
                    .filter(holds)
                    .update()
                    .$identity(identity)
                    .await
                    .map($crate::resolvers::IdentityWrite::from_rows)
            }
        });
    };
}

/// `column` compared and ordered by its bytes on the default connection's driver: `COLLATE "C"`
/// on PostgreSQL, `CAST(… AS BINARY)` on MySQL, and as it is on SQLite, which compares bytes.
/// For [`tenant_finder!`]; `column` is an identifier from the macro.
#[doc(hidden)]
pub fn __byte_ordered(column: &'static str) -> laravel::Result<laravel::db::Raw> {
    use laravel::db::SqlSafeStr as _;

    let sql = match laravel::db::default_connection()?.driver() {
        laravel::db::Driver::Postgres => format!("\"{column}\" COLLATE \"C\""),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => {
            format!("CAST(`{column}` AS BINARY)")
        }
        laravel::db::Driver::Sqlite => format!("\"{column}\""),
    };
    // `#[doc(hidden)]` in the framework: the only way to put runtime SQL text into a query.
    Ok(laravel::db::Raw::__verbatim(
        laravel::db::AssertSqlSafe(sql).into_sql_str(),
    ))
}

/// The condition "`column` holds `expected`", byte for byte, on the default connection's driver:
/// `IS NULL` for `None`; otherwise `COLLATE "C"` on PostgreSQL and `CAST(… AS BINARY)` on MySQL,
/// and the column's own comparison on SQLite, which compares bytes unless the column says
/// otherwise. For [`tenant_finder!`]; `column` is an identifier from the macro.
#[doc(hidden)]
pub fn __identity_is(
    column: &'static str,
    expected: Option<&str>,
) -> laravel::Result<laravel::db::Condition> {
    let Some(expected) = expected else {
        return Ok(laravel::db::col(column).is_null());
    };
    Ok(laravel::db::Expr::from(__byte_ordered(column)?).eq(expected.to_owned()))
}

/// A [`TenantFinder`] made from async closures. See [`find_with`] and
/// [`chunk_with`](Self::chunk_with).
pub struct FindWith<T, F, C = NotEnumerable> {
    find: F,
    chunk: C,
    tenant: PhantomData<fn() -> T>,
}

/// The [`FindWith`] default: the finder can't enumerate tenants.
#[derive(Debug, Clone, Copy, Default)]
pub struct NotEnumerable;

/// Make a [`TenantFinder`] from an async closure that takes the key.
///
/// ```
/// use laravel_rust_tenancy::resolvers::find_with;
/// use laravel_rust_tenancy::{Tenant, TenantKey};
///
/// #[derive(Clone)]
/// struct Team(String);
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.0.clone() }
/// }
///
/// let finder = find_with(|key: TenantKey| async move {
///     Ok(Some(Team(key.into())))
/// });
/// ```
pub fn find_with<T, F, Fut>(find: F) -> FindWith<T, F>
where
    T: Tenant,
    F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<T>>> + Send,
{
    FindWith {
        find,
        chunk: NotEnumerable,
        tenant: PhantomData,
    }
}

impl<T, F> FindWith<T, F, NotEnumerable> {
    /// Enumerate tenants with an async closure that implements [`TenantFinder::chunk`].
    ///
    /// ```
    /// use laravel_rust_tenancy::resolvers::find_with;
    /// use laravel_rust_tenancy::{Tenant, TenantKey};
    /// use std::num::NonZeroUsize;
    ///
    /// #[derive(Clone)]
    /// struct Team(String);
    ///
    /// impl Tenant for Team {
    ///     fn tenant_key(&self) -> String { self.0.clone() }
    /// }
    ///
    /// const KEYS: [&str; 3] = ["acme", "globex", "initech"];
    ///
    /// let finder = find_with(|key: TenantKey| async move { Ok(Some(Team(key.into()))) })
    ///     .chunk_with(|after: Option<TenantKey>, limit: NonZeroUsize| async move {
    ///         Ok(KEYS
    ///             .iter()
    ///             .filter(|key| after.as_ref().is_none_or(|after| **key > after.as_str()))
    ///             .take(limit.get())
    ///             .map(|key| Team((*key).into()))
    ///             .collect())
    ///     });
    /// ```
    pub fn chunk_with<C, Fut>(self, chunk: C) -> FindWith<T, F, C>
    where
        C: Fn(Option<TenantKey>, NonZeroUsize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = laravel::Result<Vec<T>>> + Send,
    {
        FindWith {
            find: self.find,
            chunk,
            tenant: PhantomData,
        }
    }
}

impl<T, F, Fut> TenantFinder for FindWith<T, F, NotEnumerable>
where
    T: Tenant,
    F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<T>>> + Send,
{
    type Tenant = T;

    fn find(&self, key: &TenantKey) -> impl Future<Output = laravel::Result<Option<T>>> + Send {
        (self.find)(key.clone())
    }
}

impl<T, F, Fut, C, ChunkFut> TenantFinder for FindWith<T, F, C>
where
    T: Tenant,
    F: Fn(TenantKey) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<T>>> + Send,
    C: Fn(Option<TenantKey>, NonZeroUsize) -> ChunkFut + Send + Sync + 'static,
    ChunkFut: Future<Output = laravel::Result<Vec<T>>> + Send,
{
    type Tenant = T;

    fn find(&self, key: &TenantKey) -> impl Future<Output = laravel::Result<Option<T>>> + Send {
        (self.find)(key.clone())
    }

    fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> impl Future<Output = laravel::Result<Vec<T>>> + Send {
        (self.chunk)(after.cloned(), limit)
    }
}

/// Resolves the tenant from the subdomain of a central domain: `acme.example.com` is tenant
/// `acme` when `example.com` is a central domain.
///
/// A central domain itself, a host outside every central domain, and a nested subdomain such as
/// `a.b.example.com` resolve no tenant.
///
/// ```
/// use laravel_rust_tenancy::resolvers::SubdomainResolver;
///
/// // Uses `TenancyConfig::central_domains`.
/// let resolver = SubdomainResolver::new();
///
/// // Or names the central domains itself.
/// let resolver = SubdomainResolver::with_central_domains(["example.com"]);
///
/// assert_eq!(resolver.key_for_host("acme.example.com", &[]), Some("acme".into()));
/// ```
#[derive(Debug, Clone, Default)]
pub struct SubdomainResolver {
    central_domains: Option<Vec<String>>,
}

impl SubdomainResolver {
    /// A resolver that reads the central domains from
    /// [`TenancyConfig::central_domains`](crate::TenancyConfig::central_domains).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A resolver for the given central domains, ignoring the config.
    #[must_use]
    pub fn with_central_domains<I, S>(domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            central_domains: Some(domains.into_iter().map(Into::into).collect()),
        }
    }

    /// The tenant key for `host`, given the configured central domains. Central domains set
    /// with [`with_central_domains`](Self::with_central_domains) take precedence over
    /// `config_domains`.
    ///
    /// ```
    /// use laravel_rust_tenancy::resolvers::SubdomainResolver;
    ///
    /// let resolver = SubdomainResolver::new();
    /// let central = ["example.com".to_owned()];
    ///
    /// assert_eq!(resolver.key_for_host("acme.Example.com", &central), Some("acme".into()));
    /// assert_eq!(resolver.key_for_host("example.com", &central), None);
    /// assert_eq!(resolver.key_for_host("a.b.example.com", &central), None);
    /// assert_eq!(resolver.key_for_host("acme.other.com", &central), None);
    /// ```
    #[must_use]
    pub fn key_for_host(&self, host: &str, config_domains: &[String]) -> Option<String> {
        let domains = self.central_domains.as_deref().unwrap_or(config_domains);
        let host = normalize_host(host);

        domains.iter().find_map(|domain| {
            let domain = normalize_host(domain);
            let subdomain = host.strip_suffix(&domain)?.strip_suffix('.')?;

            (!subdomain.is_empty() && !subdomain.contains('.')).then(|| subdomain.to_owned())
        })
    }
}

impl TenantResolver for SubdomainResolver {
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let key = request_host(request).and_then(|host| {
            if self.central_domains.is_some() {
                Ok(self.key_for_host(&host, &[]))
            } else {
                with_config(|config| self.key_for_host(&host, &config.central_domains))
            }
        });

        std::future::ready(key)
    }
}

/// Resolves the tenant from the request's full host through a lookup the application supplies,
/// for tenants on their own domains such as `acme.com`.
///
/// In production, Laravel rejects hosts it doesn't trust with `400 Bad Request` before routing.
/// Add tenant domains with `MiddlewareConfig::trust_hosts`.
///
/// ```
/// use laravel_rust_tenancy::resolvers::DomainResolver;
///
/// let resolver = DomainResolver::new(|host: String| async move {
///     Ok(match host.as_str() {
///         "acme.com" => Some("acme".to_owned()),
///         _ => None,
///     })
/// });
/// ```
pub struct DomainResolver<F> {
    lookup: F,
}

impl<F, Fut> DomainResolver<F>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<String>>> + Send,
{
    /// A resolver that passes the request's host, as [`normalize_host`] gives it (lowercase,
    /// without its port or a trailing dot), to `lookup`.
    pub fn new(lookup: F) -> Self {
        Self { lookup }
    }
}

impl<F, Fut> TenantResolver for DomainResolver<F>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<String>>> + Send,
{
    async fn resolve(&self, request: &Request) -> laravel::Result<Option<String>> {
        (self.lookup)(request_host(request)?).await
    }
}

/// Turns a host into a tenant key, for middleware that reads a host from somewhere other than
/// the request's `Host`, such as [`InitializeTenancyFromOrigin`](crate::middleware::InitializeTenancyFromOrigin).
/// [`SubdomainResolver`] and [`DomainResolver`] implement it exactly as they resolve a request's
/// host. The host passed in is already [normalised](normalize_host).
pub trait HostLookup: Send + Sync + 'static {
    /// The tenant key for `host`, or `None` when it names no tenant.
    ///
    /// # Errors
    ///
    /// An error fails the request with that error.
    fn key_for(&self, host: &str) -> impl Future<Output = laravel::Result<Option<String>>> + Send;
}

impl HostLookup for SubdomainResolver {
    fn key_for(&self, host: &str) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let key = if self.central_domains.is_some() {
            Ok(self.key_for_host(host, &[]))
        } else {
            with_config(|config| self.key_for_host(host, &config.central_domains))
        };
        std::future::ready(key)
    }
}

impl<F, Fut> HostLookup for DomainResolver<F>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<Option<String>>> + Send,
{
    async fn key_for(&self, host: &str) -> laravel::Result<Option<String>> {
        (self.lookup)(host.to_owned()).await
    }
}

/// The host of the request's `Origin` header, [normalised](normalize_host), or `None` when it
/// has none, sends `null`, or sends anything but a serialised origin: `http` or `https`, `://`,
/// a host name or IP literal checked as a `Host` header is, an optional port, and nothing after
/// it (no path, user, query or fragment).
///
/// **Any client can send any `Origin`.** Browsers set it and scripts can't change it, but every
/// other client chooses it freely. Use it to *identify* the tenant a browser page belongs to,
/// never to authorise anything.
///
/// # Errors
///
/// [`TenancyError::AmbiguousHost`] (`400`) when the request has more than one `Origin` header.
///
/// ```
/// use laravel_rust_tenancy::resolvers::parse_origin;
///
/// assert_eq!(parse_origin("https://Acme.Example.com:8443").as_deref(), Some("acme.example.com"));
/// assert_eq!(parse_origin("null"), None);
/// assert_eq!(parse_origin("https://acme.example.com/path"), None);
/// assert_eq!(parse_origin("https://user@acme.example.com"), None);
/// assert_eq!(parse_origin("ftp://acme.example.com"), None);
/// ```
pub fn origin_host(request: &Request) -> laravel::Result<Option<String>> {
    origin_from_headers(request.headers())
}

fn origin_from_headers(headers: &laravel::http::HeaderMap) -> laravel::Result<Option<String>> {
    let mut values = headers.get_all("origin").iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(TenancyError::AmbiguousHost { header: "Origin" }.into_error());
    }
    Ok(first
        .and_then(|value| value.to_str().ok())
        .and_then(parse_origin))
}

/// The normalised host of a serialised origin, as [`origin_host`] reads one, or `None`.
#[must_use]
pub fn parse_origin(origin: &str) -> Option<String> {
    let (scheme, authority) = origin.split_once("://")?;
    let web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
    (web && !authority.is_empty() && is_valid_host(authority)).then(|| normalize_host(authority))
}

/// Resolves the tenant from a request header, `X-Tenant` by default.
///
/// Use it for APIs whose clients are trusted to name their tenant, and authorise access to the
/// tenant separately: the header is whatever the client sends.
///
/// ```
/// use laravel_rust_tenancy::resolvers::HeaderResolver;
///
/// let resolver = HeaderResolver::new();
/// let custom = HeaderResolver::named("X-Workspace");
/// ```
#[derive(Debug, Clone)]
pub struct HeaderResolver {
    name: String,
}

impl HeaderResolver {
    /// The header [`new`](Self::new) reads.
    pub const DEFAULT: &'static str = "X-Tenant";

    /// A resolver for the `X-Tenant` header.
    #[must_use]
    pub fn new() -> Self {
        Self::named(Self::DEFAULT)
    }

    /// A resolver for the header `name`.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl Default for HeaderResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantResolver for HeaderResolver {
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let key = request
            .header(self.name.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        std::future::ready(Ok(key))
    }
}

/// Resolves the tenant from a query parameter of the request's URL, `tenant` by default:
/// `/projects?tenant=acme` is tenant `acme`.
///
/// **The parameter is chosen by whoever makes the request**, so it must never be the only thing
/// deciding which tenant an authenticated user reaches: check that the user belongs to the tenant
/// it names, for example with
/// [`EnsureUserBelongsToTenant`](crate::auth::EnsureUserBelongsToTenant). It is opt-in:
/// nothing in the package uses it unless you pass it to
/// [`InitializeTenancy`](crate::middleware::InitializeTenancy). Unlike a header, the parameter
/// is part of the URL, so Laravel's URL signature covers it.
///
/// It reads the parameter exactly as the URL carries it. The name must match byte for byte, and
/// the value isn't percent-decoded (`%61cme` and `ac+me` aren't valid keys, so they leave the
/// request unresolved). An empty value names no tenant. **A parameter given more than once**
/// (`?tenant=acme&tenant=globex`) fails the request with
/// [`TenancyError::AmbiguousTenantParameter`] (`400`) instead of choosing one.
///
/// ```
/// use laravel_rust_tenancy::resolvers::QueryResolver;
///
/// assert_eq!(QueryResolver::new().key_for_query("tenant=acme&page=2")?, Some("acme".into()));
/// assert_eq!(QueryResolver::named("team").key_for_query("team=globex")?, Some("globex".into()));
/// assert_eq!(QueryResolver::new().key_for_query("page=2")?, None);
/// assert!(QueryResolver::new().key_for_query("tenant=a&tenant=b").is_err());
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct QueryResolver {
    name: String,
}

impl QueryResolver {
    /// The parameter [`new`](Self::new) reads.
    pub const DEFAULT: &'static str = "tenant";

    /// A resolver for the `tenant` query parameter.
    #[must_use]
    pub fn new() -> Self {
        Self::named(Self::DEFAULT)
    }

    /// A resolver for the query parameter `name`.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The key a URL's query string (without the `?`) names, if it names one.
    ///
    /// # Errors
    ///
    /// [`TenancyError::AmbiguousTenantParameter`] when the parameter appears more than once.
    pub fn key_for_query(&self, query: &str) -> laravel::Result<Option<String>> {
        let mut found = None;
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            if name != self.name {
                continue;
            }
            if found.is_some() {
                return Err(TenancyError::AmbiguousTenantParameter {
                    name: self.name.clone(),
                }
                .into_error());
            }
            found = Some(value);
        }
        Ok(found.filter(|value| !value.is_empty()).map(str::to_owned))
    }
}

impl Default for QueryResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantResolver for QueryResolver {
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        let key = request
            .uri()
            .query()
            .map_or(Ok(None), |query| self.key_for_query(query));

        std::future::ready(key)
    }
}

/// Resolves the tenant from a cookie, `tenant` by default.
///
/// **A cookie says which tenant the browser last chose, not who may act for it**, and the browser
/// sends it to every host and path it was set for: with two tabs open on two tenants, both send
/// the one chosen last. Prefer a resolver that reads the URL. Where you do use it, put it behind a
/// check that the signed-in user belongs to the tenant, such as
/// [`EnsureUserBelongsToTenant`](crate::auth::EnsureUserBelongsToTenant), and have forms name the
/// tenant they were made for. It is opt-in: nothing in the package uses it unless you pass it to
/// [`InitializeTenancy`](crate::middleware::InitializeTenancy).
///
/// **Attach it after Laravel's `web` group**, which decrypts cookies: before it, the value is
/// still encrypted, isn't a valid key, and leaves the request unresolved. With
/// [`sessions_in_tenant_database`](crate::TenancyConfig::sessions_in_tenant_database) the tenant
/// must be known before the session starts, which is in that group, so the two don't go together.
/// An empty value names no tenant. **A cookie sent more than once**, as when two paths or domains
/// set it, fails the request with [`TenancyError::AmbiguousTenantCookie`] (`400`).
///
/// ```
/// use laravel_rust_tenancy::resolvers::CookieResolver;
///
/// let resolver = CookieResolver::named("team");
/// assert_eq!(resolver.key_for_header("theme=dark; team=acme")?, Some("acme".into()));
/// assert_eq!(resolver.key_for_header("theme=dark")?, None);
/// assert!(resolver.key_for_header("team=acme; team=globex").is_err());
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct CookieResolver {
    name: String,
}

impl CookieResolver {
    /// The cookie [`new`](Self::new) reads.
    pub const DEFAULT: &'static str = "tenant";

    /// A resolver for the `tenant` cookie.
    #[must_use]
    pub fn new() -> Self {
        Self::named(Self::DEFAULT)
    }

    /// A resolver for the cookie `name`.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The key a `Cookie` header's value names, if it names one.
    ///
    /// # Errors
    ///
    /// [`TenancyError::AmbiguousTenantCookie`] when the cookie appears more than once.
    pub fn key_for_header(&self, header: &str) -> laravel::Result<Option<String>> {
        let mut found = header
            .split(';')
            .filter_map(|cookie| cookie.trim().split_once('='))
            .filter(|(name, _)| *name == self.name)
            .map(|(_, value)| value);
        let value = found.next();
        if found.next().is_some() {
            return Err(TenancyError::AmbiguousTenantCookie {
                name: self.name.clone(),
            }
            .into_error());
        }
        Ok(value.filter(|value| !value.is_empty()).map(str::to_owned))
    }
}

impl Default for CookieResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantResolver for CookieResolver {
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        // HTTP/2 may split the cookies over several headers. One that isn't text can't name a key.
        let header = request
            .headers()
            .get_all("cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join("; ");

        std::future::ready(self.key_for_header(&header))
    }
}

/// Resolves the tenant from the first segment of the path: `/acme/projects` is tenant `acme`.
///
/// The segment stays in the path, so declare tenant routes under a `{tenant}` prefix.
///
/// ```
/// use laravel_rust_tenancy::resolvers::PathResolver;
///
/// assert_eq!(PathResolver::key_for_path("/acme/projects"), Some("acme".into()));
/// assert_eq!(PathResolver::key_for_path("/"), None);
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct PathResolver;

impl PathResolver {
    /// The first segment of `path`, if it has one.
    #[must_use]
    pub fn key_for_path(path: &str) -> Option<String> {
        path.trim_start_matches('/')
            .split('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
    }
}

impl TenantResolver for PathResolver {
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = laravel::Result<Option<String>>> + Send {
        std::future::ready(Ok(Self::key_for_path(request.path())))
    }
}

/// `finder.find(key)`, refusing a tenant whose key isn't exactly `key`. Every lookup by key in the
/// package goes through it, so a finder that matches by a collation (case, accents, trailing
/// spaces) or by mistake returns another tenant can't make one key run as another.
pub(crate) async fn find_exact<F: TenantFinder>(
    finder: &F,
    key: &TenantKey,
) -> laravel::Result<Option<F::Tenant>> {
    exactly(key, crate::tenancy::looking_up(finder.find(key)).await?)
}

/// [`find_exact`] for a request, which may be answered from memory: see [`remember`].
pub(crate) async fn find_for_request<F: TenantFinder>(
    finder: &F,
    key: &TenantKey,
) -> laravel::Result<Option<F::Tenant>> {
    exactly(
        key,
        crate::tenancy::looking_up(finder.__find_for_request(key)).await?,
    )
}

/// `found`, or an error when it isn't the tenant `key`.
fn exactly<T: Tenant>(key: &TenantKey, found: Option<T>) -> laravel::Result<Option<T>> {
    let Some(tenant) = found else {
        return Ok(None);
    };
    let returned = tenant.tenant_key();
    if returned == key.as_str() {
        Ok(Some(tenant))
    } else {
        Err(crate::TenancyError::FinderReturnedOtherTenant {
            requested: key.to_string(),
            returned: returned.chars().take(64).collect(),
        }
        .into_error())
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::{HeaderMap, HeaderValue};

    use super::{host_from_headers, origin_from_headers};

    #[test]
    fn one_origin_is_read_and_two_are_ambiguous() {
        let mut headers = HeaderMap::new();
        assert_eq!(origin_from_headers(&headers).unwrap(), None);
        headers.append(
            "origin",
            HeaderValue::from_static("https://acme.example.com"),
        );
        assert_eq!(
            origin_from_headers(&headers).unwrap().as_deref(),
            Some("acme.example.com")
        );
        headers.append(
            "origin",
            HeaderValue::from_static("https://globex.example.com"),
        );
        let error = origin_from_headers(&headers).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TenancyError::AmbiguousHost { header: "Origin" })
        ));
    }
    use crate::{HostSource, TenancyError};

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn ambiguous(result: laravel::Result<String>) -> bool {
        result.is_err_and(|error| {
            matches!(
                error.downcast_ref::<TenancyError>(),
                Some(TenancyError::AmbiguousHost { .. })
            )
        })
    }

    fn never() -> String {
        unreachable!("the framework's host is read only for HostSource::ForwardedHost")
    }

    #[test]
    fn the_host_header_is_read_and_forwarded_hosts_are_ignored() {
        let map = headers(&[
            ("host", "Acme.Saas.test:8080"),
            ("x-forwarded-host", "globex.saas.test"),
        ]);
        assert_eq!(
            host_from_headers(&map, None, HostSource::Host, never).unwrap(),
            "acme.saas.test"
        );
        assert_eq!(
            host_from_headers(
                &HeaderMap::new(),
                Some("acme.saas.test"),
                HostSource::Host,
                never
            )
            .unwrap(),
            "acme.saas.test"
        );
        for bad in [
            "user@acme.saas.test",
            "acme.saas.test/x",
            "acme saas",
            "[nope]",
            "a:b:c",
            "acme.saas.test:",
            "",
        ] {
            let map = headers(&[("host", bad)]);
            assert_eq!(
                host_from_headers(&map, None, HostSource::Host, never).unwrap(),
                "",
                "{bad}"
            );
        }
        let two = headers(&[("host", "acme.saas.test"), ("host", "globex.saas.test")]);
        assert!(ambiguous(host_from_headers(
            &two,
            None,
            HostSource::Host,
            never
        )));
    }

    #[test]
    fn a_forwarded_host_counts_only_when_single() {
        let one = headers(&[("host", "internal"), ("x-forwarded-host", "acme.saas.test")]);
        assert_eq!(
            host_from_headers(&one, None, HostSource::ForwardedHost, || {
                "Acme.saas.test".into()
            })
            .unwrap(),
            "acme.saas.test"
        );
        let list = headers(&[("x-forwarded-host", "globex.saas.test, acme.saas.test")]);
        assert!(ambiguous(host_from_headers(
            &list,
            None,
            HostSource::ForwardedHost,
            String::new
        )));
        let two = headers(&[
            ("x-forwarded-host", "globex.saas.test"),
            ("x-forwarded-host", "acme.saas.test"),
        ]);
        assert!(ambiguous(host_from_headers(
            &two,
            None,
            HostSource::ForwardedHost,
            String::new
        )));
    }
}
