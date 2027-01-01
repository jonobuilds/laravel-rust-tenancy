//! The `database_identity` column of `tenant_deletions`.

use laravel::db::Transaction;

/// Add `database_identity`: the identity of the tenant's database when its deletion was
/// scheduled, or `NULL` for a tenant that stores none. Compared by bytes.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .alter("tenant_deletions", |table| {
            let identity = table.string("database_identity").length(64).nullable();
            if let Some(collation) = collation {
                identity.collation(collation);
            }
        })
        .await?;
    Ok(())
}
