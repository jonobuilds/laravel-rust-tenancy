//! The central `tenant_database_users` table, for
//! [`mysql_users`](crate::mysql_users).

use laravel::db::AnyTransaction;

/// Create `tenant_database_users`: each tenant's MySQL user and its password, encrypted with the
/// application key.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenant_database_users", |table| {
            table.id();
            table.string("tenant_key").length(64).unique();
            table.string("username").length(32).unique();
            table.text("password");
            table.timestamp("created_at");
            table.timestamp("rotated_at").nullable();
        })
        .await?;
    Ok(())
}
