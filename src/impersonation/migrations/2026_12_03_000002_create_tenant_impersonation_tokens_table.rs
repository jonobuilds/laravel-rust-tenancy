//! The central `tenant_impersonation_tokens` table, for
//! [`impersonation`](crate::impersonation).

use laravel::db::AnyTransaction;

/// Create `tenant_impersonation_tokens`. A token's secret half is stored only as a bcrypt hash.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenant_impersonation_tokens", |table| {
            table.id();
            table.string("selector").length(32).unique();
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
