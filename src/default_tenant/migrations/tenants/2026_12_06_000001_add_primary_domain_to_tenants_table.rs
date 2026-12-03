//! The `primary_domain` column of the `default-tenant` feature's `tenants` table, added after
//! 0.1.0-beta.8.

use laravel::db::AnyTransaction;

/// Add `primary_domain`: the host the tenant's URLs are built on, one of its `tenant_domains`
/// rows, set by [`TenantDomain::make_primary`](crate::default_tenant::TenantDomain::make_primary).
/// `NULL` for a tenant reached at its subdomain. Unique, so no two tenants share one, and
/// compared by its bytes as `tenant_domains.domain` is. No foreign key: one to `tenant_domains`
/// would make MySQL refuse to delete a tenant that has a primary domain. The package's own
/// writes keep it one of the tenant's domains instead.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .alter("tenants", |table| {
            let column = table.string("primary_domain").nullable();
            if let Some(collation) = collation {
                column.collation(collation);
            }
            column.unique();
        })
        .await?;
    Ok(())
}
