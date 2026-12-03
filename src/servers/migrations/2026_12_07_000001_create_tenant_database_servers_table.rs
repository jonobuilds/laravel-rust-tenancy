//! The central `tenant_database_servers` table, for [`servers`](crate::servers).

use laravel::db::AnyTransaction;

/// Create `tenant_database_servers`: one row per approved tenant database server.
///
/// - `name`: what `Tenant::database_server` returns, compared by bytes.
/// - `driver`: `postgres` or `mysql`, the template connection's.
/// - `host`, `port`: where it's reached, the host normalised (lowercase, no trailing dot).
/// - `username`, `password`: its admin account, the password encrypted with the application key.
/// - `admin_database`: the database the admin account connects to.
/// - `fingerprints`: the fingerprints accepted for it, one per line.
/// - `plaintext`: `1` when it was registered with `--insecure-plaintext`.
/// - `shared_account`: `1` when it was registered with `--insecure-shared-admin-account`.
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let collation = match tx.driver() {
        laravel::db::Driver::Postgres => Some("C"),
        laravel::db::Driver::MySql | laravel::db::Driver::MariaDb => Some("utf8mb4_bin"),
        laravel::db::Driver::Sqlite => None,
    };
    tx.schema()
        .create("tenant_database_servers", |table| {
            table.id();
            let name = table.string("name").length(32);
            if let Some(collation) = collation {
                name.collation(collation);
            }
            name.unique();
            table.string("driver").length(16);
            table.string("host").length(255);
            table.big_integer("port");
            table.string("username").length(128);
            table.text("password");
            table.string("admin_database").length(64);
            table.text("fingerprints");
            table.big_integer("plaintext");
            table.big_integer("shared_account");
            table.timestamp("created_at");
        })
        .await?;
    Ok(())
}
