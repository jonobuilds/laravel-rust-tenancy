//! The default tenant model's primary domain: `TenantDomain::make_primary`, `detach`,
//! `clear_primary_domain` and `domains_of`, and what keeps a primary domain from reaching another
//! tenant, on the driver `TENANCY_TEST_DRIVER` selects. Skips without
//! `TENANCY_TEST_DATABASE_URL`, except on SQLite.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::default_tenant::{self, TenantDomain, TenantRecord, TenantRecords};
use laravel_rust_tenancy::resolvers::TenantFinder as _;
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, tenancy, urls};
use support::{
    PREFIX, database_builder_on, database_url, process_key, url_or_unreachable, with_database,
    with_database_name,
};

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("primary_{label}")))
}

fn helpers_app() -> Application {
    primary_app("helpers")
}

fn constraint_app() -> Application {
    primary_app("fk")
}

/// Single-database mode: the tables are central either way, and no tenant database is needed.
fn primary_app(label: &str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central(label)), |config| {
        config.mode = Mode::SingleDatabase;
    })
    .with_migrations(default_tenant::migrations())
    .with_migrations(default_tenant::domain_migrations())
    .with_services(|app| {
        app.instance(Tenants::new(TenantRecords));
    })
    .create()
}

async fn record(key: &str) -> TenantRecord {
    TenantRecords
        .find(&TenantKey::parse(key).unwrap())
        .await
        .unwrap()
        .unwrap()
}

async fn primary_of(key: &str) -> Option<String> {
    record(key).await.primary_domain
}

/// `tenants.key`, quoted for the driver: `key` is reserved in MySQL.
fn key_column() -> &'static str {
    if support::driver() == support::TestDriver::MySql {
        "`key`"
    } else {
        "\"key\""
    }
}

/// Run `sql` centrally and return its error, if any.
async fn central_sql(sql: &str) -> Option<String> {
    let sql = sql.replace("{key}", key_column());
    tenancy::central(async move {
        laravel::db::default_connection()
            .unwrap()
            .query(support::q(&sql))
            .statement()
            .await
            .err()
            .map(|error| error.to_string())
    })
    .await
}

#[laravel::test(app = helpers_app)]
async fn a_primary_domain_is_one_of_the_tenants_own(app: Application) {
    let Some(url) = database_url("a_primary_domain_is_one_of_the_tenants_own") else {
        return;
    };
    with_database(&url, &central("helpers"), async {
        app.command("migrate").await.assert_successful();
        TenantRecord::register("acme", "Acme").await.unwrap();
        TenantRecord::register("globex", "Globex").await.unwrap();
        TenantDomain::attach("app.acme.test", "acme").await.unwrap();
        TenantDomain::attach("www.acme.test", "acme").await.unwrap();
        TenantDomain::attach("globex.test", "globex").await.unwrap();

        // No primary domain: URLs use the subdomain.
        assert_eq!(primary_of("acme").await, None);
        let subdomain = urls::origin(&record("acme").await).unwrap();
        assert!(!subdomain.contains("acme.test"), "{subdomain}");

        // Normalised, then stored; URLs use it.
        TenantDomain::make_primary("App.Acme.Test.", "acme")
            .await
            .unwrap();
        assert_eq!(primary_of("acme").await.as_deref(), Some("app.acme.test"));
        let origin = urls::origin(&record("acme").await).unwrap();
        assert!(origin.ends_with("://app.acme.test"), "{origin}");

        // Replacing it keeps the old one attached.
        TenantDomain::make_primary("www.acme.test", "acme")
            .await
            .unwrap();
        assert_eq!(primary_of("acme").await.as_deref(), Some("www.acme.test"));
        let domains: Vec<String> = default_tenant::domains_of("acme")
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.domain)
            .collect();
        assert_eq!(domains, ["app.acme.test", "www.acme.test"]);

        // Another tenant's domain, or one nobody has, is refused, and nothing changes.
        for domain in ["globex.test", "nowhere.test"] {
            let error = TenantDomain::make_primary(domain, "acme")
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::DomainNotAttached { .. })
                ),
                "{error}"
            );
        }
        assert_eq!(primary_of("acme").await.as_deref(), Some("www.acme.test"));
        assert_eq!(primary_of("globex").await, None);
        assert!(
            TenantDomain::make_primary("app.acme.test", "Not A Key")
                .await
                .is_err()
        );

        // Detaching another tenant's domain does nothing.
        assert!(!TenantDomain::detach("globex.test", "acme").await.unwrap());
        assert_eq!(
            default_tenant::find_domain("globex.test".into())
                .await
                .unwrap()
                .as_deref(),
            Some("globex")
        );

        // Detaching the primary domain clears it, in the same transaction.
        assert!(TenantDomain::detach("www.acme.test", "acme").await.unwrap());
        assert_eq!(primary_of("acme").await, None);
        assert_eq!(
            default_tenant::find_domain("www.acme.test".into())
                .await
                .unwrap(),
            None
        );

        // Clearing it leaves the domains attached.
        TenantDomain::make_primary("app.acme.test", "acme")
            .await
            .unwrap();
        default_tenant::clear_primary_domain("acme").await.unwrap();
        assert_eq!(primary_of("acme").await, None);
        assert_eq!(default_tenant::domains_of("acme").await.unwrap().len(), 1);
    })
    .await;
}

#[laravel::test(app = constraint_app)]
async fn a_stale_primary_domain_never_reaches_another_tenant(app: Application) {
    let Some(url) = database_url("a_stale_primary_domain_never_reaches_another_tenant") else {
        return;
    };
    with_database(&url, &central("fk"), async {
        app.command("migrate").await.assert_successful();
        TenantRecord::register("acme", "Acme").await.unwrap();
        TenantRecord::register("globex", "Globex").await.unwrap();
        TenantDomain::attach("app.acme.test", "acme").await.unwrap();
        TenantDomain::attach("globex.test", "globex").await.unwrap();
        TenantDomain::make_primary("app.acme.test", "acme")
            .await
            .unwrap();

        // Two tenants can't share a primary domain, however the row is written.
        let error = central_sql(
            "UPDATE tenants SET primary_domain = 'app.acme.test' WHERE {key} = 'globex'",
        )
        .await;
        assert!(error.is_some(), "globex shares acme's primary domain");

        // The domain's row deleted directly, past the package, leaves acme's primary stale.
        assert_eq!(
            central_sql("DELETE FROM tenant_domains WHERE domain = 'app.acme.test'").await,
            None
        );
        assert_eq!(primary_of("acme").await.as_deref(), Some("app.acme.test"));
        // It resolves to nobody, and can't be attached to another tenant, whose requests acme's
        // links would then reach.
        assert_eq!(
            default_tenant::find_domain("app.acme.test".into())
                .await
                .unwrap(),
            None
        );
        let error = TenantDomain::attach("app.acme.test", "globex")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("another tenant's primary domain"), "{error}");
        // Acme can have it back.
        TenantDomain::attach("app.acme.test", "acme").await.unwrap();

        // Deleting a tenant with a primary domain deletes its domains, on every driver.
        assert_eq!(
            central_sql("DELETE FROM tenants WHERE {key} = 'acme'").await,
            None
        );
        assert_eq!(
            default_tenant::find_domain("app.acme.test".into())
                .await
                .unwrap(),
            None
        );
        // Then the domain is free for another tenant.
        TenantDomain::attach("app.acme.test", "globex")
            .await
            .unwrap();
        TenantDomain::make_primary("app.acme.test", "globex")
            .await
            .unwrap();
        assert_eq!(primary_of("globex").await.as_deref(), Some("app.acme.test"));
    })
    .await;
}
