//! The central `tenant_deletions` table of scheduled tenant deletions.

use laravel::db::AnyTransaction;

/// Create `tenant_deletions`: at most one row per tenant, its key compared by bytes, with the
/// time it's due and the time a run claimed it.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_deletions", |table| {
            table.id();
            let key = table.string("tenant_key").length(64);
            if let Some(collation) = collation {
                key.collation(collation);
            }
            table.timestamp("delete_after");
            table.timestamp("started_at").nullable();
            table.timestamps();
            table.unique(["tenant_key"]);
            table.index(["delete_after"]);
        })
        .await?;
    Ok(())
}
