//! The `default-tenant` feature end to end, in both modes, on the driver `TENANCY_TEST_DRIVER`
//! selects: central migrations, `TenantRecord`, `TenantRecords`, domains through
//! `DomainResolver`, provisioning, and the not-ready state.

#![cfg(feature = "default-tenant")]
// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::model::model;
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use laravel_rust_tenancy::default_tenant::{self, TenantDomain, TenantRecord, TenantRecords};
use laravel_rust_tenancy::middleware::InitializeTenancy;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::{DomainResolver, TenantFinder as _};
use laravel_rust_tenancy::{Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy};
use support::{
    PREFIX, database_builder_on, database_url, process_key, url_or_unreachable, with_cleanup,
    with_database, with_database_name,
};

fn central(mode: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("dt_{mode}")))
}

fn app(mode: Mode) -> Application {
    let label = if mode == Mode::Database {
        "db"
    } else {
        "single"
    };
    app_on(mode, label)
}

/// [`app`] with its own central database, `label`, for a test that runs beside the others.
fn app_on(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_migrations(default_tenant::migrations())
    .with_migrations(default_tenant::domain_migrations())
    .with_services(|app| {
        app.instance(Tenants::new(TenantRecords));
    })
    .with_routing(|routing, _config| {
        routing.routes(|route: &mut Router| {
            route
                .middleware(InitializeTenancy::new(
                    DomainResolver::new(default_tenant::find_domain),
                    TenantRecords,
                ))
                .group(|route| {
                    route.get("/whoami", || async {
                        let tenant = tenancy::current::<TenantRecord>()?;
                        let database = support::current_database().await;
                        Ok::<_, laravel::Error>(format!(
                            "{}|{}|{database}",
                            tenant.key, tenant.name
                        ))
                    });
                    route.get("/posts", || async {
                        let posts = Post::for_tenant()?.order_by("id").get().await?;
                        Ok::<_, laravel::Error>(
                            posts
                                .into_iter()
                                .map(|post| post.title)
                                .collect::<Vec<_>>()
                                .join(","),
                        )
                    });
                });
        });
    })
    .create()
}

fn orphan_app() -> Application {
    app_on(Mode::Database, "orphan")
}

fn database_app() -> Application {
    app(Mode::Database)
}

fn single_app() -> Application {
    app(Mode::SingleDatabase)
}

async fn request(app: &Application, host: &str, path: &str) -> (u16, String) {
    let response = app.get(format!("http://{host}{path}")).await;
    (response.status().as_u16(), response.text())
}

/// R5-7 and R5-5: what `TenantDomain::attach` refuses, and what `find_domain` never resolves.
async fn refused_domains(globex: &str) {
    // R5-7: lower-case ASCII host names only; an IDN is attached as punycode.
    let idn = TenantDomain::attach("àcme.example.test", globex)
        .await
        .unwrap_err()
        .to_string();
    assert!(idn.contains("punycode"), "{idn}");
    for host in ["acme_x.example.test", "acme example.test", "[::1]"] {
        assert!(
            TenantDomain::attach(host, globex).await.is_err(),
            "{host} was attached"
        );
    }
    // R5-5: another tenant's subdomain of the tenant URL domain (here `APP_URL`'s host)
    // can't be attached.
    let app_host = url::Url::parse(&laravel::config().app.url)
        .unwrap()
        .host_str()
        .unwrap()
        .to_owned();
    let squat = TenantDomain::attach(&format!("other.{app_host}"), globex)
        .await
        .unwrap_err()
        .to_string();
    assert!(squat.contains("another tenant's subdomain"), "{squat}");
    assert_eq!(
        default_tenant::find_domain("àcme.example.test".into())
            .await
            .unwrap(),
        None
    );
}

#[laravel::test(app = database_app)]
async fn the_default_tenant_model_works_end_to_end_with_a_database_per_tenant(app: Application) {
    let Some(url) =
        database_url("the_default_tenant_model_works_end_to_end_with_a_database_per_tenant")
    else {
        return;
    };
    let acme = process_key("dt_acme");
    let globex = process_key("dt_globex");
    with_database(&url, &central("db"), async {
        with_cleanup(&url, &[acme.clone(), globex.clone()], async {
            app.command("migrate").await.assert_successful();

            let record = TenantRecord::register(&acme, "Acme").await.unwrap();
            TenantRecord::register(&globex, "Globex").await.unwrap();
            TenantDomain::attach("Acme.Example.TEST.", &acme)
                .await
                .unwrap();
            TenantDomain::attach("globex.example.test", &globex)
                .await
                .unwrap();
            assert!(TenantRecord::register("Not A Key", "x").await.is_err());
            assert!(
                TenantDomain::attach("other.example.test", "../x")
                    .await
                    .is_err()
            );
            refused_domains(&globex).await;

            // The finder generated by `tenant_finder!` finds and walks the rows.
            let found = TenantRecords
                .find(&TenantKey::parse(&acme).unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(found.name, "Acme");
            let all = TenantRecords
                .chunk(None, std::num::NonZeroUsize::new(10).unwrap())
                .await
                .unwrap();
            assert_eq!(
                all.iter()
                    .map(|record| record.key.clone())
                    .collect::<Vec<_>>(),
                [acme.clone(), globex.clone()]
            );

            // Row and domain exist, the database doesn't: not ready.
            assert_eq!(request(&app, "acme.example.test", "/whoami").await.0, 503);
            // An unknown host is no tenant.
            assert_eq!(request(&app, "nobody.example.test", "/whoami").await.0, 404);

            let tenants = Tenants::new(TenantRecords);
            let report = tenants.provision(&record).await.unwrap();
            // The finder stored the new database's identity on the row.
            let stored = row(&acme).await.database_identity;
            assert!(stored.is_some());
            assert_eq!(stored, report.identity);
            assert_eq!(
                request(&app, "ACME.example.test:8080", "/whoami").await,
                (200, format!("{acme}|Acme|{PREFIX}{acme}"))
            );
            assert_eq!(request(&app, "globex.example.test", "/whoami").await.0, 503);

            // The console commands walk the same rows.
            app.command("tenants:create-database --migrate")
                .await
                .assert_successful()
                .assert_output_contains(&format!("{globex}: created database"));
            assert_eq!(
                request(&app, "globex.example.test", "/whoami").await,
                (200, format!("{globex}|Globex|{PREFIX}{globex}"))
            );

            assert!(row(&globex).await.database_identity.is_some());

            tenants.deprovision(&record).await.unwrap();
            assert_eq!(
                row(&acme).await.database_identity,
                None,
                "deprovision clears it"
            );
            assert_eq!(request(&app, "acme.example.test", "/whoami").await.0, 503);
        })
        .await;
    })
    .await;
}

async fn row(key: &str) -> TenantRecord {
    TenantRecords
        .find(&TenantKey::parse(key).unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// The built-in model tracks database identities: a row deleted without deprovisioning leaves
/// an orphan, and the next tenant with the key is refused it, by requests and by the console,
/// until an operator drops it.
#[laravel::test(app = orphan_app)]
async fn the_default_tenant_model_never_serves_an_orphan_to_the_next_tenant(app: Application) {
    let Some(url) =
        database_url("the_default_tenant_model_never_serves_an_orphan_to_the_next_tenant")
    else {
        return;
    };
    let key = process_key("dt_reused");
    with_database(&url, &central("orphan"), async {
        with_cleanup(&url, std::slice::from_ref(&key), async {
            app.command("migrate").await.assert_successful();
            let first = TenantRecord::register(&key, "First").await.unwrap();
            TenantDomain::attach("orphan.example.test", &key)
                .await
                .unwrap();
            Tenants::new(TenantRecords).provision(&first).await.unwrap();
            assert_eq!(request(&app, "orphan.example.test", "/whoami").await.0, 200);

            // The row is deleted on its own, and a new tenant takes the key.
            tenancy::central(
                TenantRecord::query()
                    .filter(TenantRecord::key.eq(key.clone()))
                    .delete(),
            )
            .await
            .unwrap();
            TenantRecord::register(&key, "Second").await.unwrap();
            // Its domain went with the old row; the new tenant attaches it again.
            let _ = TenantDomain::attach("orphan.example.test", &key).await;
            // The error says the identity isn't recorded, and names the command that records it.
            let refused = app.get("http://orphan.example.test/whoami").await;
            refused.assert_status(500);
            match refused.error().and_then(laravel::Error::downcast_ref) {
                Some(
                    error @ TenancyError::DatabaseIdentityMismatch {
                        recorded: false, ..
                    },
                ) => {
                    let message = error.to_string();
                    assert!(
                        message.contains("no database identity recorded"),
                        "{message}"
                    );
                    assert!(
                        message.contains(&format!("tenants:record-identity --tenant={key}")),
                        "{message}"
                    );
                }
                other => panic!("{other:?}"),
            }
            for command in [
                format!("tenants:create-database --migrate --tenant={key}"),
                format!("tenants:mark-ready --tenant={key}"),
            ] {
                app.command(&command)
                    .await
                    .assert_exit_code(1)
                    .assert_error_output_contains("tenants:record-identity");
            }
            assert_eq!(row(&key).await.database_identity, None);
            // `tenants:doctor` lists it, with the command.
            app.command("tenants:doctor")
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("no database identity recorded")
                .assert_output_contains(&format!("tenants:record-identity --tenant={key}"));

            // `tenants:record-identity` needs a tenant or `--all`; once told, it adopts.
            app.command("tenants:record-identity")
                .await
                .assert_exit_code(1);
            app.command(&format!("tenants:record-identity --tenant={key}"))
                .await
                .assert_successful()
                .assert_output_contains("recorded");
            assert_eq!(request(&app, "orphan.example.test", "/whoami").await.0, 200);
            app.command(&format!("tenants:record-identity --tenant={key}"))
                .await
                .assert_successful()
                .assert_output_contains("already recorded");
            // Recorded: no longer listed. (Other tests' databases share the server, so the
            // command's exit code isn't this test's to assert.)
            app.command("tenants:doctor")
                .await
                .assert_output_missing(&format!("tenants:record-identity --tenant={key}"));
        })
        .await;
    })
    .await;
}

#[model(hooks)]
pub struct Post {
    pub id: i64,
    pub tenant_id: String,
    pub title: String,
}

belongs_to_tenant!(Post, tenant_id);

#[laravel::test(app = single_app)]
async fn the_default_tenant_model_works_end_to_end_in_single_database_mode(app: Application) {
    let Some(url) =
        database_url("the_default_tenant_model_works_end_to_end_in_single_database_mode")
    else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        support::execute(
            "CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, title TEXT NOT NULL)",
        )
        .await;

        let acme = TenantRecord::register("acme", "Acme").await.unwrap();
        TenantRecord::register("globex", "Globex").await.unwrap();
        TenantDomain::attach("acme.example.test", "acme").await.unwrap();
        TenantDomain::attach("globex.example.test", "globex").await.unwrap();
        for (tenant, title) in [("acme", "A1"), ("globex", "G1"), ("acme", "A2")] {
            tenancy::run(&TenantRecords.find(&TenantKey::parse(tenant).unwrap()).await.unwrap().unwrap(), async {
                Post::create().title(title.to_owned()).await
            })
            .await
            .unwrap()
            .unwrap();
        }

        assert_eq!(
            request(&app, "acme.example.test", "/posts").await,
            (200, "A1,A2".to_owned())
        );
        assert_eq!(
            request(&app, "globex.example.test", "/posts").await,
            (200, "G1".to_owned())
        );
        assert_eq!(request(&app, "nobody.example.test", "/posts").await.0, 404);

        // Single-database mode has no databases to provision.
        let error = Tenants::new(TenantRecords).provision(&acme).await.unwrap_err();
        assert!(
            matches!(
                error.downcast_ref(),
                Some(TenancyError::RequiresDatabaseMode { .. })
            ),
            "{error}"
        );
    })
    .await;
}
