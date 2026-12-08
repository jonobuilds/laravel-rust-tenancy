//! Milestone 6: `TenantRef` in database-per-tenant mode, with the `database` queue driver.
//!
//! The central database is `tenancy_test_c_ref_<pid>`, so the test can write to it. It holds the
//! queue tables, a `seen` table, and an `invoices` row with the **same key** as the tenant's row.
//! A `TenantRef` loads the tenant's row. A plain model field, which the worker reloads before
//! `TenantAware` runs, loaded the central row silently under `laravel-rust` 0.2; 0.3 records the
//! model's connection, so the reload is a query on the tenant's connection outside its scope,
//! which the package refuses: the job fails, and no wrong row is read.

// Tests stay async so `#[laravel::test]` runs them inside the application's context. Their
// futures hold the framework's query futures, which are large; boxing them would only add noise.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::model;
use laravel::queue::job;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::jobs::{JobTenant, TenantAware};
use laravel_rust_tenancy::models::{TenantModel, TenantRef};
use laravel_rust_tenancy::resolvers::{FindWith, find_with};
use laravel_rust_tenancy::{TenancyError, TenantKey, tenancy, tenant_model};
use support::{
    CENTRAL, PREFIX, Team, database_builder_on, database_url, execute, process_key,
    url_or_unreachable, with_database, with_database_name, with_keys,
};

#[model]
pub struct Invoice {
    pub id: i64,
    pub label: String,
}

tenant_model!(Invoice);

mod queue_tables {
    laravel::queue::tables!();
}

type Finder = FindWith<Team, fn(TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>>>;

fn teams() -> Finder {
    fn find(key: TenantKey) -> std::future::Ready<laravel::Result<Option<Team>>> {
        std::future::ready(Ok(Some(Team(key.into()))))
    }
    find_with(find as fn(_) -> _)
}

async fn record(job: &str, label: &str) -> laravel::Result<()> {
    laravel::db::connection(CENTRAL)?
        .query(support::q("INSERT INTO seen (job, label) VALUES ($1, $2)"))
        .bind(job)
        .bind(label)
        .statement()
        .await?;
    Ok(())
}

/// Holds the invoice as a model field: the worker reloads it, on its recorded tenant connection,
/// before `TenantAware` enters the tenant.
#[derive(laravel::queue::Queueable)]
struct WithModel {
    tenant: JobTenant,
    invoice: Invoice,
}

#[job(name = "tenancy_tests.with_model")]
impl WithModel {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        record("model", &self.invoice.label).await
    }
}

/// Holds the invoice as a `TenantRef`: loaded inside the tenant scope.
#[derive(laravel::queue::Queueable)]
struct WithRef {
    tenant: JobTenant,
    invoice: TenantRef<Invoice>,
}

#[job(name = "tenancy_tests.with_ref")]
impl WithRef {
    fn middleware(&self) -> TenantAware<Finder> {
        TenantAware::new(&self.tenant, teams())
    }

    async fn handle(self) -> laravel::Result<()> {
        let invoice = self.invoice.load().await?;
        record("ref", &invoice.label).await
    }
}

fn central_database() -> String {
    format!("{PREFIX}{}", process_key("c_ref"))
}

fn ref_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central_database()), |_| {})
        .with_config(|config, _env| {
            config.queue.default = "database".into();
        })
        .create()
}

async fn create_invoices(label: &'static str) {
    execute("CREATE TABLE invoices (id BIGINT PRIMARY KEY, label TEXT NOT NULL)").await;
    laravel::db::default_connection()
        .unwrap()
        .query(support::q(
            "INSERT INTO invoices (id, label) VALUES (1, $1)",
        ))
        .bind(label)
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = ref_app)]
async fn tenant_ref_loads_the_tenants_row_where_a_model_field_fails(app: Application) {
    let Some(url) = database_url("tenant_ref_loads_the_tenants_row_where_a_model_field_fails")
    else {
        return;
    };

    with_database(&url, &central_database(), async {
        // Central: queue tables, `seen`, and invoice 1 labelled CENTRAL.
        laravel::db::connection(CENTRAL)
            .unwrap()
            .transaction(async |tx| queue_tables::migrate(tx).await)
            .await
            .unwrap();
        execute("CREATE TABLE seen (job TEXT NOT NULL, label TEXT NOT NULL)").await;
        create_invoices("CENTRAL").await;

        with_keys(&url, vec![process_key("ref_t")], |teams| async move {
            let tenant = &teams[0];
            tenancy::run(tenant, async {
                create_invoices("TENANT").await;
                let invoice = Invoice::find(1).await?.expect("the tenant's invoice");
                assert_eq!(invoice.label, "TENANT");

                WithModel {
                    tenant: JobTenant::require()?,
                    invoice: invoice.clone(),
                }
                .dispatch()
                .on_queue("refs")
                .await?;
                WithRef {
                    tenant: JobTenant::require()?,
                    invoice: TenantRef::from_key(invoice.id),
                }
                .dispatch()
                .on_queue("refs")
                .await?;
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap()
            .unwrap();

            // The queue stores TenantRef as the bare key, not as a model.
            let payloads: Vec<String> = laravel::db::connection(CENTRAL)
                .unwrap()
                .query(support::q("SELECT payload FROM jobs ORDER BY id"))
                .select()
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get("payload").unwrap())
                .collect();
            assert!(payloads[1].contains(r#""invoice":1"#), "{}", payloads[1]);

            app.command("queue:work database --queue=refs --stop-when-empty --sleep=0")
                .await
                .assert_successful();

            let seen: Vec<(String, String)> = laravel::db::connection(CENTRAL)
                .unwrap()
                .query(support::q("SELECT job, label FROM seen ORDER BY job"))
                .select()
                .await
                .unwrap()
                .iter()
                .map(|row| (row.try_get("job").unwrap(), row.try_get("label").unwrap()))
                .collect();
            // The model job never ran: not with the central row (0.2's silent failure), nor at
            // all.
            assert_eq!(seen, [("ref".to_owned(), "TENANT".to_owned())]);
            let failed: Vec<String> = laravel::db::connection(CENTRAL)
                .unwrap()
                .query(support::q("SELECT error FROM failed_jobs"))
                .select()
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get("error").unwrap())
                .collect();
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(
                failed[0].contains("ran outside that tenant's scope"),
                "{failed:?}"
            );

            // Outside a tenant scope, load refuses; inside, a missing row is a 404.
            let reference = TenantRef::<Invoice>::from_key(1);
            let error = reference.load().await.unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&TenancyError::NoTenant));
            let error = tenancy::run(tenant, TenantRef::<Invoice>::from_key(99).load())
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&TenancyError::TenantRowNotFound));
            assert_eq!(error.status(), 404);
        })
        .await;
    })
    .await;
}

#[test]
fn tenant_ref_serialises_as_the_bare_key() {
    let reference = TenantRef::<Invoice>::from_key(42);
    assert_eq!(serde_json::to_string(&reference).unwrap(), "42");
    let back: TenantRef<Invoice> = serde_json::from_str("42").unwrap();
    assert_eq!(*back.key(), 42);
    let _ = <Invoice as TenantModel>::unscoped;
}
