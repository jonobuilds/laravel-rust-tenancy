use laravel::http::StatusCode;

/// The errors this package returns, wrapped in a [`laravel::Error`].
///
/// Find one in a returned error with [`laravel::Error::downcast_ref`]:
///
/// ```
/// use laravel_tenancy::{TenancyError, TenantKey};
///
/// let error = TenantKey::parse("../etc").unwrap_err();
///
/// assert!(matches!(
///     error.downcast_ref::<TenancyError>(),
///     Some(TenancyError::InvalidKey { .. })
/// ));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TenancyError {
    /// Tenant-scoped work ran with no current tenant.
    ///
    /// This is a bug in the calling code rather than a bad request, so it renders as `500`.
    #[error("no tenant is set; run tenant-scoped work inside `tenancy::run`")]
    NoTenant,

    /// A tenant key isn't 1 to 64 ASCII letters, digits, `_` or `-`.
    #[error("invalid tenant key `{key}`: expected 1 to 64 ASCII letters, digits, `_` or `-`")]
    InvalidKey {
        /// The rejected key, truncated to 64 characters.
        key: String,
    },

    /// The current tenant isn't of the type that [`tenancy::current`](crate::tenancy::current)
    /// asked for.
    #[error("the current tenant is not a `{expected}`")]
    WrongTenantType {
        /// The requested type's name.
        expected: &'static str,
    },
}

impl TenancyError {
    /// The HTTP status the error renders with.
    ///
    /// ```
    /// use laravel_tenancy::TenancyError;
    ///
    /// assert_eq!(TenancyError::NoTenant.status(), 500);
    /// ```
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::InvalidKey { .. } => StatusCode::NOT_FOUND,
            Self::NoTenant | Self::WrongTenantType { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Wrap the error in a [`laravel::Error`] with its [`status`](Self::status).
    ///
    /// ```
    /// use laravel_tenancy::TenancyError;
    ///
    /// let error = TenancyError::NoTenant.into_error();
    ///
    /// assert_eq!(error.status(), 500);
    /// assert!(error.is::<TenancyError>());
    /// ```
    #[track_caller]
    pub fn into_error(self) -> laravel::Error {
        laravel::Error::new(self.status(), self)
    }
}
