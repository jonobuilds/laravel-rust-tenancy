//! The optional central `tenant_domains` table of the `default-tenant` feature.

use laravel::db::AnyTransaction;

/// Create `tenant_domains`: a unique host, the tenant key it belongs to, and timestamps. Rows go
/// when their tenant's row does. The key has the `tenants.key` column's binary collation, which
/// MySQL's foreign key requires.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_domains", |table| {
            table.id();
            table.string("domain").unique();
            let key = table.string("tenant_key");
            if let Some(collation) = collation {
                key.collation(collation);
            }
            key.index();
            table.timestamps();
            table
                .foreign(["tenant_key"])
                .references("tenants", ["key"])
                .cascade_on_delete();
        })
        .await?;
    Ok(())
}
