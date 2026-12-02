//! The optional central `tenant_domains` table of the `default-tenant` feature.

use laravel::db::AnyTransaction;

/// Create `tenant_domains`: a unique host, the tenant key it belongs to, and timestamps. Rows go
/// when their tenant's row does.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenant_domains", |table| {
            table.id();
            table.string("domain").unique();
            table.string("tenant_key").index();
            table.timestamps();
            table
                .foreign(["tenant_key"])
                .references("tenants", ["key"])
                .cascade_on_delete();
        })
        .await?;
    Ok(())
}
