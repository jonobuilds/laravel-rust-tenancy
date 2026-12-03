//! The `purpose` column of `tenant_impersonation_tokens`, added after 0.1.0-beta.9.

use laravel::db::AnyTransaction;

/// Add `purpose`: what a token is for, `impersonation` or `handoff`. Existing tokens are
/// impersonation tokens. A token is redeemed only by the function for its purpose, so a handoff
/// token can't start an impersonation, nor an impersonation token a plain sign-in.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("tenant_impersonation_tokens", |table| {
            table.string("purpose").length(16).default("impersonation");
        })
        .await?;
    Ok(())
}
