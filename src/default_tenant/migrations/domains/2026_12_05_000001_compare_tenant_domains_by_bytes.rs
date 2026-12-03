//! The `tenant_domains.domain` column compared by bytes, added in 0.1.0-beta.4.

use laravel::db::AnyTransaction;

/// Give `domain` a binary collation, as `tenants.key` has: MySQL's default collation ignores
/// case and accents, so a look-alike host would equal another tenant's. SQLite compares by bytes
/// already. The unique index stays.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => "C",
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => "utf8mb4_bin",
        laravel::db::Driver::Sqlite => return Ok(()),
    };
    tx.schema()
        .alter("tenant_domains", |table| {
            table.string("domain").collation(collation).change();
        })
        .await?;
    Ok(())
}
