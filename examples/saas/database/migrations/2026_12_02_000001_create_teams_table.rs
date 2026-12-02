use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("teams", |table| {
            table.id();
            table.string("slug").unique();
            table.string("name");
        })
        .await?;

    // Example data: two tenants.
    tx.query("INSERT INTO teams (slug, name) VALUES ('acme', 'Acme'), ('globex', 'Globex')")
        .statement()
        .await?;
    Ok(())
}
