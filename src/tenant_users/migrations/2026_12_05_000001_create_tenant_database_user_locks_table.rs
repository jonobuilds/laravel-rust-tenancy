//! The central `tenant_database_user_locks` table (0.1.0-beta.7): one row per per-tenant lock.

use laravel::db::AnyTransaction;

/// Create `tenant_database_user_locks`: a row per lock name (`roles:{key}`, `migrate:{database}`),
/// locked `FOR UPDATE` while the lock is held. Tenant accounts hold no privilege on it, so none
/// can take or block a lock.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_database_user_locks", |table| {
            table.id();
            let name = table.string("name").length(191);
            if let Some(collation) = collation {
                name.collation(collation);
            }
            name.unique();
        })
        .await?;
    Ok(())
}
