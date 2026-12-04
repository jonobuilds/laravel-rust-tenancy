use laravel::db::AnyTransaction;

/// The registered database server each team's database is on, or `NULL` for the default
/// server. Set it before the team is provisioned: moving a team between servers isn't
/// supported. See the package's "Database servers" page.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("teams", |table| {
            table.string("database_server").length(32).nullable();
        })
        .await?;
    Ok(())
}
