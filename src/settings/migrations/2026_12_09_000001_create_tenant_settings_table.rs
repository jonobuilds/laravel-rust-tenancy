//! The central `tenant_settings` table of per-tenant settings.

use laravel::db::AnyTransaction;

/// Create `tenant_settings`: one row per tenant and setting name, both compared by bytes, with
/// the value as JSON text.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_settings", |table| {
            table.id();
            for (name, length) in [("tenant_key", 64), ("name", 191)] {
                let column = table.string(name).length(length);
                if let Some(collation) = collation {
                    column.collation(collation);
                }
            }
            table.text("value");
            table.timestamps();
            table.unique(["tenant_key", "name"]);
        })
        .await?;
    Ok(())
}
