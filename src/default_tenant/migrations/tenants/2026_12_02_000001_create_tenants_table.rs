//! The central `tenants` table of the `default-tenant` feature.

use laravel::db::AnyTransaction;

/// Create `tenants`: an id, a unique tenant key, a name and timestamps.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenants", |table| {
            table.id();
            table.string("key").unique();
            table.string("name");
            table.timestamps();
        })
        .await?;
    Ok(())
}
