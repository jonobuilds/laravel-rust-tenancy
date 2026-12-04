//! The `server` column of `tenant_database_users`, for [`servers`](crate::servers).

use laravel::db::AnyTransaction;

/// Add `server`: the registered server the tenant's account is on, or `NULL` for the default
/// server. Compared by bytes.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .alter("tenant_database_users", |table| {
            let server = table.string("server").length(32).nullable();
            if let Some(collation) = collation {
                server.collation(collation);
            }
        })
        .await?;
    Ok(())
}
