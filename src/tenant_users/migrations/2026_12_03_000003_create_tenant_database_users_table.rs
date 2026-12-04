//! The central `tenant_database_users` table, for
//! [`tenant_users`](crate::tenant_users).

use laravel::db::AnyTransaction;

/// Create `tenant_database_users`: each tenant's MySQL user and its password, encrypted with the
/// application key.
///
/// The key and user name are compared by bytes (`C` on PostgreSQL, `utf8mb4_bin` on MySQL;
/// SQLite compares bytes), as `tenants.key` is.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_database_users", |table| {
            table.id();
            let key = table.string("tenant_key").length(64);
            if let Some(collation) = collation {
                key.collation(collation);
            }
            key.unique();
            let username = table.string("username").length(32);
            if let Some(collation) = collation {
                username.collation(collation);
            }
            username.unique();
            table.text("password");
            table.timestamp("created_at");
            table.timestamp("rotated_at").nullable();
        })
        .await?;
    Ok(())
}
