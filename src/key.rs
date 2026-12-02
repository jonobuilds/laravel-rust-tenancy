use std::fmt;

use crate::TenancyError;

/// A validated tenant key: 1 to 64 lowercase ASCII letters, digits, `_` or `-`, that is
/// `[a-z0-9_-]{1,64}`.
///
/// The package only builds connection names, database names, cache keys and SQL literals from a
/// `TenantKey`, never from an unvalidated string. Keys are lowercase-only so that a tenant can't
/// meet another on a case-insensitive database, file system, collation or host: an uppercase key
/// is rejected, never folded.
///
/// ```
/// use laravel_rust_tenancy::TenantKey;
///
/// let key = TenantKey::parse("acme-01")?;
/// assert_eq!(key.as_str(), "acme-01");
///
/// assert!(TenantKey::parse("").is_err());
/// assert!(TenantKey::parse("acme; DROP DATABASE").is_err());
/// assert!(TenantKey::parse("Acme").is_err());
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantKey(String);

impl TenantKey {
    /// The longest key allowed, in bytes.
    pub const MAX_LEN: usize = 64;

    /// Validate `key`.
    ///
    /// # Errors
    ///
    /// Returns [`TenancyError::InvalidKey`] when `key` is empty, longer than
    /// [`MAX_LEN`](Self::MAX_LEN), or contains anything but lowercase ASCII letters, digits, `_`
    /// or `-`. An uppercase letter is rejected, not folded to lowercase.
    ///
    /// Inside a Laravel application, returns [`TenancyError::ReservedKey`] for a key in
    /// [`TenancyConfig::reserved_keys`](crate::TenancyConfig::reserved_keys) (`www`, `api`,
    /// `admin` and others by default). Every key the package uses passes through here, so a
    /// reserved key never resolves to a tenant, can't be entered and can't be provisioned.
    ///
    /// ```
    /// use laravel_rust_tenancy::TenantKey;
    ///
    /// assert!(TenantKey::parse("tenant_42").is_ok());
    /// assert!(TenantKey::parse("ténant").is_err());
    /// assert!(TenantKey::parse("Tenant_42").is_err());
    /// ```
    pub fn parse(key: impl AsRef<str>) -> laravel::Result<Self> {
        let key = key.as_ref();
        if Self::is_valid(key) {
            if is_reserved(key) {
                return Err(TenancyError::ReservedKey {
                    key: key.to_owned(),
                }
                .into_error());
            }
            Ok(Self(key.to_owned()))
        } else {
            Err(TenancyError::InvalidKey {
                key: key.chars().take(Self::MAX_LEN).collect(),
            }
            .into_error())
        }
    }

    /// Whether `key` would pass [`parse`](Self::parse).
    ///
    /// ```
    /// use laravel_rust_tenancy::TenantKey;
    ///
    /// assert!(TenantKey::is_valid("acme"));
    /// assert!(!TenantKey::is_valid("a".repeat(65).as_str()));
    /// ```
    #[must_use]
    pub fn is_valid(key: &str) -> bool {
        (1..=Self::MAX_LEN).contains(&key.len())
            && key
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    }

    /// The key as a string slice.
    ///
    /// ```
    /// use laravel_rust_tenancy::TenantKey;
    ///
    /// assert_eq!(TenantKey::parse("acme")?.as_str(), "acme");
    /// # Ok::<_, laravel::Error>(())
    /// ```
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether the application reserves `key`. Outside an application, or without the package's
/// configuration, nothing is reserved.
fn is_reserved(key: &str) -> bool {
    laravel::context::Context::current().is_some()
        && crate::config::with_config(|config| {
            config.reserved_keys.iter().any(|reserved| reserved == key)
        })
        .unwrap_or(false)
}

impl fmt::Display for TenantKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TenantKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<TenantKey> for String {
    fn from(key: TenantKey) -> Self {
        key.0
    }
}
