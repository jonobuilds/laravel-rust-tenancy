//! The central `tenant_resources` table of resource syncing.

use laravel::db::AnyTransaction;

/// Create `tenant_resources`: which tenants hold a copy of which central row. One row per
/// resource name, global id and tenant key, each compared by bytes.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_resources", |table| {
            table.id();
            for (name, length) in [("resource", 64), ("global_id", 191), ("tenant_key", 64)] {
                let column = table.string(name).length(length);
                if let Some(collation) = collation {
                    column.collation(collation);
                }
            }
            table.timestamps();
            table.unique(["resource", "global_id", "tenant_key"]);
            table.index(["tenant_key"]);
        })
        .await?;
    Ok(())
}
