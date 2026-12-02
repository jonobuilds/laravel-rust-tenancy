//! The central `tenant_impersonation_tokens` table, for
//! [`impersonation`](crate::impersonation).

use laravel::db::AnyTransaction;

/// Create `tenant_impersonation_tokens`. A token's secret half is stored only as a bcrypt hash.
/// The lookup half compares by bytes (`C` on PostgreSQL, `utf8mb4_bin` on MySQL, SQLite's
/// default), so a token differing only in case finds nothing.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_impersonation_tokens", |table| {
            table.id();
            let selector = table.string("selector").length(32);
            if let Some(collation) = collation {
                selector.collation(collation);
            }
            selector.unique();
            table.string("verifier_hash").length(100);
            table.string("tenant_key").length(64);
            table.string("tenant_identity").length(64).nullable();
            table.string("user_id");
            table.string("guard");
            table.text("redirect_path");
            table.string("started_by");
            table.timestamp("expires_at");
            table.timestamp("consumed_at").nullable();
            table.timestamp("created_at");
        })
        .await?;
    Ok(())
}
