/// A tenant, implemented by the application on its own model.
///
/// ```
/// use laravel_tenancy::Tenant;
///
/// #[derive(Clone)]
/// struct Team { id: u64 }
///
/// impl Tenant for Team {
///     fn tenant_key(&self) -> String { self.id.to_string() }
/// }
///
/// assert_eq!(Team { id: 7 }.connection_name(), "tenant_7");
/// ```
pub trait Tenant: Send + Sync + Clone + 'static {
    /// A stable identifier, stored in context and in job payloads.
    ///
    /// It must be 1 to 64 ASCII letters, digits, `_` or `-`. [`tenancy::run`](crate::tenancy::run)
    /// rejects any other key.
    fn tenant_key(&self) -> String;

    /// In database-per-tenant mode, the name of this tenant's database connection.
    fn connection_name(&self) -> String {
        format!("tenant_{}", self.tenant_key())
    }
}
