//! The central `tenant_pending_databases` table, for [`pending`](crate::pending).

use laravel::db::AnyTransaction;

/// Create `tenant_pending_databases`: one row per pending database, made before the database
/// and deleted after it's dropped or claimed.
///
/// - `name`: the database, `{pending_database_prefix}` and 24 random letters and digits.
/// - `identity`: the identity its marker carries, written before the database is made.
/// - `state`: `creating` until it's migrated, then `available`; `claiming` while a claim moves
///   it to a tenant, which records `claimed_by` (the tenant's key, or nothing) and `claimed_at`.
/// - `migrations`: the tenant migrations it was built with, one name per line, in order.
///
/// Strings compare by bytes (`C` on PostgreSQL, `utf8mb4_bin` on MySQL; SQLite compares bytes).
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_pending_databases", |table| {
            table.id();
            let name = table.string("name").length(64);
            if let Some(collation) = collation {
                name.collation(collation);
            }
            name.unique();
            let identity = table.string("identity").length(64);
            if let Some(collation) = collation {
                identity.collation(collation);
            }
            let state = table.string("state").length(16);
            if let Some(collation) = collation {
                state.collation(collation);
            }
            let claimed_by = table.string("claimed_by").length(64).nullable();
            if let Some(collation) = collation {
                claimed_by.collation(collation);
            }
            table.text("migrations");
            table.timestamp("created_at");
            table.timestamp("claimed_at").nullable();
        })
        .await?;
    Ok(())
}
