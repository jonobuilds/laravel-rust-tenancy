//! The single-database guard and the query methods Laravel Rust 0.7 added: `update_from`, which
//! writes with values from other rows, and the locks `lock_for_no_key_update` and `lock_only`.

#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::db::{self, col, values};
use laravel::model::model;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::{Mode, TenancyError, belongs_to_tenant, tenancy};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    url_or_unreachable, with_database, with_database_name,
};

#[model(hooks)]
pub struct Product {
    pub id: i64,
    pub tenant_id: String,
    pub stock: i64,
}
belongs_to_tenant!(Product, tenant_id);

#[model(hooks)]
pub struct Restock {
    pub id: i64,
    pub tenant_id: String,
    pub product_id: i64,
    pub quantity: i64,
}
belongs_to_tenant!(Restock, tenant_id);

fn central(test: &str) -> String {
    format!("{PREFIX}{}", process_key(test))
}

fn build(test: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central(test)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .create()
}

fn update_app() -> Application {
    build("update_from")
}

fn locks_app() -> Application {
    build("new_locks")
}

async fn create_tables() {
    for sql in [
        "CREATE TABLE products (id BIGINT PRIMARY KEY, tenant_id VARCHAR(64) NOT NULL, \
         stock BIGINT NOT NULL)",
        "CREATE TABLE restocks (id BIGINT PRIMARY KEY, tenant_id VARCHAR(64) NOT NULL, \
         product_id BIGINT NOT NULL, quantity BIGINT NOT NULL)",
        "CREATE TABLE totals (id BIGINT PRIMARY KEY, stock BIGINT NOT NULL)",
        "INSERT INTO products VALUES (1, 'acme', 10), (2, 'acme', 20), (3, 'globex', 30)",
        // Acme's restock 12 names Globex's product.
        "INSERT INTO restocks VALUES (10, 'acme', 1, 5), (11, 'globex', 3, 7), \
         (12, 'acme', 3, 100)",
        "INSERT INTO totals VALUES (1, 0), (3, 0)",
    ] {
        execute(sql).await;
    }
}

/// Every product's stock, by ID, whoever's it is.
async fn stock() -> Vec<i64> {
    let products = db::table("products").order_by("id");
    products.pluck("stock").await.unwrap()
}

fn refused(result: laravel::Result<u64>) -> bool {
    match result {
        Ok(rows) => panic!("wrote {rows} rows"),
        Err(error) => matches!(
            error.downcast_ref(),
            Some(TenancyError::UncheckedTenantWrite { .. })
        ),
    }
}

#[laravel::test(app = update_app)]
async fn an_update_from_other_rows_changes_only_the_tenants(_app: Application) {
    let Some(url) = database_url("an_update_from_other_rows_changes_only_the_tenants") else {
        return;
    };
    Box::pin(with_database(&url, &central("update_from"), async {
        create_tables().await;
        Box::pin(tenancy::run(&Team("acme".into()), async {
            let paired = || col("restocks.product_id").eq(Product::id);
            let more = || values! { stock: col("products.stock") + col("restocks.quantity") };
            let ours = || Product::for_tenant().unwrap();

            // Without `for_tenant()`, and for another's rows, on every driver.
            assert!(refused(
                Product::query()
                    .update_from("restocks", paired(), more())
                    .await
            ));
            assert!(refused(
                db::table("products")
                    .update_from("restocks", paired(), more())
                    .await
            ));
            assert!(refused(
                Product::query()
                    .filter(Product::tenant_id.eq("globex"))
                    .update_from("restocks", paired(), more())
                    .await
            ));
            // The tenant in the pairing condition is a bound value, which the guard can't see.
            assert!(refused(
                Product::query()
                    .update_from("restocks", paired() & Product::tenant_id.eq("acme"), more())
                    .await
            ));
            // A row can't be given to another tenant, by value or from a row.
            for tenant in [
                values! { tenant_id: "globex" },
                values! { tenant_id: col("restocks.tenant_id") },
            ] {
                assert!(refused(
                    ours().update_from("restocks", paired(), tenant).await
                ));
            }
            assert_eq!(stock().await, [10, 20, 30]);

            let updated = ours().update_from("restocks", paired(), more()).await;
            if driver() == TestDriver::MySql {
                // MySQL joins the source to the table, and an update of joined tables can write to
                // each of them, so the guard refuses the statement whatever it assigns.
                assert!(refused(updated));
                assert_eq!(stock().await, [10, 20, 30]);
            } else {
                assert_eq!(updated.unwrap(), 1);
                // Not Globex's product, which Acme's restock 12 names.
                assert_eq!(stock().await, [15, 20, 30]);
                // An `OR` in the pairing stays inside it.
                let any = paired() | col("restocks.quantity").gt(0);
                let updated = ours()
                    .update_from("restocks", any, values! { stock: 1 })
                    .await;
                assert_eq!(updated.unwrap(), 2);
                assert_eq!(stock().await, [1, 1, 30]);
                // A subquery as the source.
                let sums = db::table("restocks")
                    .select(("product_id", col("quantity").sum().alias("quantity")))
                    .group_by(["product_id"]);
                let updated = ours()
                    .update_from(
                        db::sub(sums, "sums"),
                        col("sums.product_id").eq(Product::id),
                        values! { stock: 2 },
                    )
                    .await;
                assert_eq!(updated.unwrap(), 1);
                assert_eq!(stock().await, [2, 1, 30]);
            }

            // Into a table that isn't tenants', from one that is: a read of it, which nothing
            // scopes, as `docs/single-database.md` says. MySQL's join is refused here too.
            let copied = db::table("totals")
                .update_from(
                    "products",
                    col("products.id").eq(col("totals.id")),
                    values! { stock: col("products.stock") },
                )
                .await;
            if driver() == TestDriver::MySql {
                assert!(refused(copied));
            } else {
                assert_eq!(copied.unwrap(), 2);
            }
        }))
        .await
        .unwrap();

        // Central code isn't restricted, on any driver.
        let updated = Product::query()
            .update_from(
                "restocks",
                col("restocks.id").eq(11) & col("restocks.product_id").eq(Product::id),
                values! { stock: col("restocks.quantity") },
            )
            .await;
        assert_eq!(updated.unwrap(), 1);
        assert_eq!(stock().await[2], 7);
    }))
    .await;
}

#[laravel::test(app = locks_app)]
async fn the_new_locks_read_only_the_tenants_rows(_app: Application) {
    let Some(url) = database_url("the_new_locks_read_only_the_tenants_rows") else {
        return;
    };
    Box::pin(with_database(&url, &central("new_locks"), async {
        execute(
            "CREATE TABLE products (id BIGINT PRIMARY KEY, tenant_id VARCHAR(64) NOT NULL, \
             stock BIGINT NOT NULL)",
        )
        .await;
        execute("INSERT INTO products VALUES (1, 'acme', 10), (3, 'globex', 30)").await;
        Box::pin(tenancy::run(&Team("acme".into()), async {
            let locked = db::transaction(async |_tx| {
                let ours = || Product::for_tenant().unwrap();
                Ok([
                    ours().lock_for_no_key_update().get().await?,
                    ours()
                        .lock_for_update()
                        .lock_only(["products"])
                        .get()
                        .await?,
                    ours()
                        .lock_for_no_key_update()
                        .lock_only(["products"])
                        .skip_locked()
                        .get()
                        .await?,
                ])
            })
            .await
            .unwrap();
            for products in locked {
                let ids: Vec<i64> = products.iter().map(|product| product.id).collect();
                assert_eq!(ids, [1]);
            }
            // The lock authorises no write.
            let result = db::transaction(async |_tx| {
                Product::query().lock_for_no_key_update().get().await?;
                Product::query()
                    .filter(Product::id.eq(3))
                    .update_values(values! { stock: 0 })
                    .await
            })
            .await;
            assert!(refused(result));
            assert_eq!(stock().await, [10, 30]);
        }))
        .await
        .unwrap();
    }))
    .await;
}
