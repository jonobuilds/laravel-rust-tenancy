use laravel::db::AnyTransaction;

/// Each team's database identity, which provisioning stores through `Teams` and deprovisioning
/// clears, so a database left behind by an earlier team with the same slug is never served to a
/// new one. See the package's "Database identity" page.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("teams", |table| {
            table.string("database_identity").length(64).nullable();
        })
        .await?;
    Ok(())
}
