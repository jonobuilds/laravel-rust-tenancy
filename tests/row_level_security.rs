//! Row-level security in single-database mode: PostgreSQL itself shows a tenant only its rows,
//! whatever the query says. PostgreSQL only; the other drivers run the refusals.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::model::{create, model};
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::{
    Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, deletion, resolvers::find_with, rls,
    tenancy,
};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, driver, process_key, url_or_unreachable,
    with_database, with_database_name,
};

#[model(hooks, table = "rls_posts")]
struct Post {
    id: i64,
    tenant_id: String,
    title: String,
}

belongs_to_tenant!(Post, tenant_id);

#[model(table = "rls_comments")]
struct Comment {
    id: i64,
    rls_post_id: i64,
    body: String,
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("rls_{label}")))
}

fn app_with(label: &'static str, row_url: Option<String>) -> Application {
    let url = url_or_unreachable();
    database_builder_on(&url, &with_database_name(&url, &central(label)), |config| {
        config.mode = Mode::SingleDatabase;
        config.row_level_security = true;
        // A view needs no policies of its own.
        config.tenant_tables = vec!["rls_titles".into()];
        config.max_open_tenants = std::num::NonZeroUsize::new(2);
    })
    .with_config(move |config, _| {
        if let Some(url) = row_url {
            let url = with_database_name(&url, &central(label));
            config
                .database
                .add_connection("rows", ConnectionConfig::new(url));
            config
                .section_mut::<laravel_rust_tenancy::TenancyConfig>()
                .row_connection = Some("rows".into());
        }
    })
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
    })
    .create()
}

fn superuser_url() -> Option<String> {
    std::env::var("TENANCY_TEST_POSTGRES_SUPERUSER_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

/// An application that boots on PostgreSQL, and elsewhere one without row-level security.
fn app() -> Application {
    if driver() == TestDriver::Postgres {
        app_with("rows", None)
    } else {
        support::database_builder(&url_or_unreachable(), |_| {}).create()
    }
}

fn superuser_app() -> Application {
    if driver() == TestDriver::Postgres {
        app_with("super", superuser_url())
    } else {
        support::database_builder(&url_or_unreachable(), |_| {}).create()
    }
}

async fn tables() {
    for sql in [
        "CREATE TABLE rls_posts (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, title TEXT NOT NULL)",
        "CREATE TABLE rls_comments (id BIGINT PRIMARY KEY, \
         rls_post_id BIGINT NOT NULL REFERENCES rls_posts (id) ON DELETE CASCADE, body TEXT NOT NULL)",
    ] {
        support::execute(sql).await;
    }
    support::execute("CREATE VIEW rls_titles AS SELECT title FROM rls_posts").await;
}

async fn protect() {
    laravel::db::transaction(async |tx| {
        rls::protect(tx, "rls_posts", "tenant_id").await?;
        rls::protect_child(tx, "rls_comments", "rls_post_id", "rls_posts", "id").await
    })
    .await
    .unwrap();
}

/// Every title a query that forgot the tenant reads.
async fn titles() -> Vec<String> {
    let rows = support::query("SELECT title FROM rls_posts ORDER BY title")
        .select()
        .await
        .unwrap();
    rows.iter()
        .map(|row| row.try_get("title").unwrap())
        .collect()
}

async fn comments() -> i64 {
    support::query("SELECT count(*) FROM rls_comments")
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

fn refused(error: &laravel::Error, says: &str) {
    assert!(
        matches!(
            error.downcast_ref::<TenancyError>(),
            Some(TenancyError::RowLevelSecurity { .. })
        ) && error.to_string().contains(says),
        "{error}"
    );
}

#[laravel::test(app = app)]
async fn the_server_shows_a_tenant_only_its_rows(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = support::database_url("row_level_security") else {
        return;
    };
    with_database(&url, &central("rows"), async {
        let (acme, globex) = (Team("acme".into()), Team("globex".into()));
        // Nor before the tables are there: nothing would look at them again.
        let error = Box::pin(tenancy::run(&acme, titles())).await.unwrap_err();
        refused(&error, "no such table");
        tables().await;
        // A table without its policies: no tenant is entered.
        let error = Box::pin(tenancy::run(&acme, titles())).await.unwrap_err();
        refused(&error, "no policies: rls_posts");
        app.command("tenants:doctor")
            .await
            .assert_failed()
            .assert_error_output_contains("have no policies");
        // A child's parent goes first.
        let error = laravel::db::transaction(async |tx| {
            rls::protect_child(tx, "rls_comments", "rls_post_id", "rls_posts", "id").await
        })
        .await
        .unwrap_err();
        refused(&error, "protect it first");
        laravel::db::transaction(async |tx| rls::protect(tx, "rls_posts", "tenant_id").await)
            .await
            .unwrap();
        app.command("tenants:doctor")
            .await
            .assert_successful()
            .assert_error_output_contains(
                "no policies, so every tenant sees all their rows: rls_comments",
            );
        protect().await;
        app.command("tenants:doctor")
            .await
            .assert_successful()
            .assert_error_output_missing("rls_comments");

        for (id, team) in [(1, &acme), (2, &globex)] {
            Box::pin(tenancy::run(team, async move {
                let title = format!("of {}", team.0);
                let post = create!(Post {
                    id: id,
                    tenant_id: team.0.clone(),
                    title: title
                })
                .await?;
                create!(Comment {
                    id: id,
                    rls_post_id: post.id,
                    body: "hi"
                })
                .await?;
                Ok::<_, laravel::Error>(())
            }))
            .await
            .unwrap()
            .unwrap();
        }

        // Another permissive policy, added later, shows nobody else's rows.
        support::execute("CREATE POLICY open ON rls_posts USING (true)").await;
        Box::pin(tenancy::run(&acme, async {
            assert_eq!(titles().await, ["of acme"]);
            assert_eq!(comments().await, 1);
            // Inside another tenant, and central work inside a tenant.
            Box::pin(tenancy::run(&globex, async {
                assert_eq!(titles().await, ["of globex"]);
            }))
            .await
            .unwrap();
            assert_eq!(tenancy::central(titles()).await, Vec::<String>::new());
            assert_eq!(titles().await, ["of acme"]);
            // The setting is the package's.
            for sql in [
                "SELECT set_config('tenancy.tenant_key', 'globex', false)",
                "RESET ALL",
            ] {
                let error = support::query(sql).statement().await.unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref::<TenancyError>(),
                        Some(TenancyError::OutsideTenantDatabase { .. })
                    ),
                    "{error}"
                );
            }
        }))
        .await
        .unwrap();

        // No tenant: no rows, and none can be added.
        assert_eq!(titles().await, Vec::<String>::new());
        let error = support::query("INSERT INTO rls_posts VALUES (3, 'acme', 'x')")
            .statement()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("row-level security"), "{error}");

        // Deleting a tenant's rows is central work on them, and leaves the other's.
        let deleted = deletion::delete_rows("acme").await.unwrap();
        assert_eq!((deleted[0].table, deleted[0].rows), ("rls_posts", 1));
        assert_eq!(
            Box::pin(tenancy::run(&acme, titles())).await.unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            Box::pin(tenancy::run(&globex, titles())).await.unwrap(),
            ["of globex"]
        );

        laravel::db::transaction(async |tx| rls::unprotect(tx, "rls_comments").await)
            .await
            .unwrap();
        assert_eq!(comments().await, 1, "no policy hides it from central code");
    })
    .await;
}

/// Policies don't apply to a superuser, so tenants may not log in as one.
#[laravel::test(app = superuser_app)]
async fn a_role_that_bypasses_policies_is_refused(_app: Application) {
    if driver() != TestDriver::Postgres || superuser_url().is_none() {
        return;
    }
    let Some(url) = support::database_url("row_level_security_superuser") else {
        return;
    };
    with_database(&url, &central("super"), async {
        tables().await;
        protect().await;
        let error = Box::pin(tenancy::run(&Team("acme".into()), async {}))
            .await
            .unwrap_err();
        refused(&error, "BYPASSRLS");
        // The suite's own role may not end a superuser's session to drop the database.
        laravel::db::manager().disconnect("rows");
    })
    .await;
}

/// It's PostgreSQL's, for tenants that share a database: anything else doesn't boot.
#[test]
fn it_needs_postgres_and_shared_tables() {
    let app = support::database_builder(&support::unreachable_url(), |config| {
        config.row_level_security = true;
        if driver() != TestDriver::Postgres {
            config.mode = Mode::SingleDatabase;
        }
    })
    .create();
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(app.boot())
        .unwrap_err();
    refused(&error, "");
}
