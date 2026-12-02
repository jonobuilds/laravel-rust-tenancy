//! The central `tenants` table of the `default-tenant` feature.

use laravel::db::AnyTransaction;

/// Create `tenants`: an id, a unique tenant key, a name and timestamps. The key compares by its
/// bytes (collation `C` on PostgreSQL, `utf8mb4_bin` on MySQL, SQLite's default), the order the
/// package walks tenants in.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenants", |table| {
            table.id();
            let key = table.string("key");
            if let Some(collation) = collation {
                key.collation(collation);
            }
            key.unique();
            table.string("name");
            table.timestamps();
        })
        .await?;
    Ok(())
}
