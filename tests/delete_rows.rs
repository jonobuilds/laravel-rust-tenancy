//! `deletion::delete_rows`: a shared database's rows of one tenant go from every tenant table, in
//! an order the foreign keys allow, or not at all. On the driver `TENANCY_TEST_DRIVER` selects;
//! tests that need a server skip without one.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::model;
use laravel_rust_tenancy::deletion::{DeletedRows, delete_rows};
use laravel_rust_tenancy::{Mode, TenancyError, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, execute, process_key,
    scalar, unreachable_url, url_or_unreachable, with_database, with_database_name,
};

/// By name, first; by foreign keys, last.
#[model(hooks)]
pub struct Account {
    pub id: i64,
    pub tenant_id: String,
}
belongs_to_tenant!(Account, tenant_id);

#[model(hooks)]
pub struct Invoice {
    pub id: i64,
    pub tenant_id: String,
    pub account_id: i64,
}
belongs_to_tenant!(Invoice, tenant_id);

#[model(hooks)]
pub struct Payment {
    pub id: i64,
    pub tenant_id: String,
    pub invoice_id: i64,
}
belongs_to_tenant!(Payment, tenant_id);

fn shared(test: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("rows_{test}")))
}

fn app(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &shared(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

/// `tenant_a`'s and `tenant_b`'s rows, which refer to each other in a chain. MySQL ignores a
/// foreign key written on its column.
async fn seed() {
    execute(
        "CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
         parent_id BIGINT, FOREIGN KEY (parent_id) REFERENCES accounts (id))",
    )
    .await;
    execute(
        "CREATE TABLE invoices (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
         account_id BIGINT NOT NULL, FOREIGN KEY (account_id) REFERENCES accounts (id))",
    )
    .await;
    execute(
        "CREATE TABLE payments (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
         invoice_id BIGINT NOT NULL, FOREIGN KEY (invoice_id) REFERENCES invoices (id))",
    )
    .await;
    execute("INSERT INTO accounts (id, tenant_id, parent_id) VALUES (1, 'tenant_a', NULL), (2, 'tenant_a', 1), (3, 'tenant_b', NULL)").await;
    execute("INSERT INTO invoices (id, tenant_id, account_id) VALUES (1, 'tenant_a', 1), (2, 'tenant_b', 3)").await;
    execute("INSERT INTO payments (id, tenant_id, invoice_id) VALUES (1, 'tenant_a', 1), (2, 'tenant_b', 2)").await;
}

async fn count(table: &str, tenant: &str) -> String {
    let sql = format!("SELECT count(*)::text FROM {table} WHERE tenant_id = '{tenant}'");
    tenancy::central(async move { scalar(&sql).await }).await
}

fn deleted(rows: [u64; 3]) -> Vec<DeletedRows> {
    ["accounts", "invoices", "payments"]
        .into_iter()
        .zip(rows)
        .map(|(table, rows)| DeletedRows { table, rows })
        .collect()
}

fn order_app() -> Application {
    app("order")
}

#[laravel::test(app = order_app)]
async fn deletes_one_tenants_rows_whatever_refers_to_them(_app: Application) {
    let Some(url) = database_url("deletes_one_tenants_rows_whatever_refers_to_them") else {
        return;
    };
    with_database(&url, &shared("order"), async {
        tenancy::central(seed()).await;
        assert_eq!(delete_rows("tenant_a").await.unwrap(), deleted([2, 1, 1]));
        for table in ["accounts", "invoices", "payments"] {
            assert_eq!(count(table, "tenant_a").await, "0", "{table}");
            assert_eq!(count(table, "tenant_b").await, "1", "{table}");
        }
        // Again, as a retried deletion does.
        assert_eq!(delete_rows("tenant_a").await.unwrap(), deleted([0, 0, 0]));

        let error = tenancy::run(&Team("tenant_b".into()), delete_rows("tenant_b"))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(TenancyError::DeletionInTenantScope { .. })
        ));
        assert_eq!(count("payments", "tenant_b").await, "1");
    })
    .await;
}

fn held_app() -> Application {
    app("held")
}

#[laravel::test(app = held_app)]
async fn deletes_nothing_when_an_undeclared_table_refers_to_a_row(_app: Application) {
    let Some(url) = database_url("deletes_nothing_when_an_undeclared_table_refers_to_a_row") else {
        return;
    };
    with_database(&url, &shared("held"), async {
        tenancy::central(async {
            seed().await;
            execute(
                "CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, account_id BIGINT NOT NULL, \
                 FOREIGN KEY (account_id) REFERENCES accounts (id))",
            )
            .await;
            execute("INSERT INTO notes (account_id) VALUES (1)").await;
        })
        .await;
        let error = delete_rows("tenant_a").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("still referred to in: accounts"),
            "{error:#}"
        );
        assert_eq!(count("accounts", "tenant_a").await, "2");
        assert_eq!(count("invoices", "tenant_a").await, "1");
        assert_eq!(count("payments", "tenant_a").await, "1");
    })
    .await;
}

fn per_tenant_app() -> Application {
    database_builder(&unreachable_url(), |_| {}).create()
}

#[laravel::test(app = per_tenant_app)]
async fn refuses_a_database_per_tenant(_app: Application) {
    let error = delete_rows("tenant_a").await.unwrap_err();
    assert!(
        error.to_string().contains("single-database mode"),
        "{error}"
    );
}
