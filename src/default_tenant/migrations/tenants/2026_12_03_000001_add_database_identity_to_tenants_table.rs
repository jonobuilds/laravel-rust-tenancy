//! The `database_identity` column of the `default-tenant` feature's `tenants` table, added in
//! 0.1.0-beta.4.

use laravel::db::AnyTransaction;

/// Add `database_identity`: the identity of the tenant's database, stored by provisioning and
/// cleared by deprovisioning. `NULL` until the tenant is provisioned. Tenants that existed before
/// it was added get theirs from `tenants:record-identity`.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("tenants", |table| {
            table.string("database_identity").length(64).nullable();
        })
        .await?;
    Ok(())
}
