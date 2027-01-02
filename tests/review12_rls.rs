//! Review 12: what row-level security must close in single-database mode, each with a statement
//! the package's own guards let through. PostgreSQL only.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use laravel::Application;
use laravel::config::database::ConnectionConfig;
use laravel::model::model;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, belongs_to_tenant, rls, tenancy};
use support::{
    CENTRAL, PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute,
    process_key, scalar, url_or_unreachable, with_database, with_database_name,
};

#[model(hooks, table = "r12_posts")]
struct Post {
    id: i64,
    tenant_id: String,
    title: String,
}

belongs_to_tenant!(Post, tenant_id);

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r12_rls_{label}")))
}

fn superuser_url() -> Option<String> {
    std::env::var("TENANCY_TEST_POSTGRES_SUPERUSER_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

/// With `bypassing`, central code logs in as a role policies don't apply to, and tenants as the
/// suite's ordinary one.
fn app_with(label: &'static str, bypassing: bool) -> Application {
    let url = url_or_unreachable();
    if driver() != TestDriver::Postgres {
        return support::database_builder(&url, |_| {}).create();
    }
    let ordinary = with_database_name(&url, &central(label));
    let default = match superuser_url().filter(|_| bypassing) {
        Some(url) => with_database_name(&url, &central(label)),
        None => ordinary.clone(),
    };
    database_builder_on(&url, &default, |config| {
        config.mode = Mode::SingleDatabase;
        config.row_level_security = true;
    })
    .with_config(move |config, _| {
        if bypassing {
            config
                .database
                .add_connection("rows", ConnectionConfig::new(ordinary));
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

fn ordinary_app() -> Application {
    app_with("ordinary", false)
}

fn bypassing_app() -> Application {
    app_with("bypassing", true)
}

fn team(key: &str) -> Team {
    Team(key.to_owned())
}

/// A protected table with a post of `acme`'s (1) and one of `globex`'s (2).
async fn posts() {
    execute(
        "CREATE TABLE r12_posts (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
         title TEXT NOT NULL)",
    )
    .await;
    execute("INSERT INTO r12_posts VALUES (1, 'acme', 'of acme'), (2, 'globex', 'of globex')")
        .await;
    laravel::db::transaction(async |tx| rls::protect(tx, "r12_posts", "tenant_id").await)
        .await
        .unwrap();
}

async fn title(key: &str) -> String {
    tenancy::run(&team(key), scalar("SELECT max(title) FROM r12_posts"))
        .await
        .unwrap()
}

const COUNT: &str = "SELECT count(*) FROM r12_posts";

#[laravel::test(app = ordinary_app)]
async fn what_the_guards_let_through_stays_inside_the_tenant(_app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let Some(url) = database_url("r12_rls_ordinary") else {
        return;
    };
    with_database(&url, &central("ordinary"), async {
        posts().await;
        tenancy::run(&team("acme"), async {
            // A model whose key is another tenant's row's: the hooks check its own tenant column.
            let mut post = Post::for_tenant().unwrap().first().await.unwrap().unwrap();
            post.id = 2;
            let _ = post.update().title("stolen".to_owned()).await;
            let _ = post.delete().await;

            // Raw SQL with no tenant in it, in each form.
            execute(
                "UPDATE r12_posts SET title = title || '!' WHERE id > 0 AND tenant_id = 'acme'",
            )
            .await;
            assert_eq!(scalar(COUNT).await, "1");
            let every = "SELECT count(*) FROM (SELECT * FROM r12_posts) AS every";
            assert_eq!(scalar(every).await, "1");

            // A task that lost the tenant keeps its connection, and with it the policies. The
            // central connection, by name, finds nothing.
            let lost = laravel::task::spawn(async { scalar(COUNT).await });
            assert_eq!(lost.await.unwrap(), "1");
            let central = laravel::db::connection(CENTRAL).unwrap();
            let rows = central.query(COUNT).scalar::<i64>().await.unwrap();
            assert_eq!(rows, Some(0));
        })
        .await
        .unwrap();
        assert_eq!(title("globex").await, "of globex");
        assert_eq!(title("acme").await, "of acme!");

        // Two tenants at once, each on sessions of its own.
        let (acme, globex) = tokio::join!(title("acme"), title("globex"));
        assert_eq!((acme.as_str(), globex.as_str()), ("of acme!", "of globex"));

        // A session opened in the place of a lost one has the tenant too, and so does one whose
        // transaction failed.
        tenancy::run(&team("acme"), async {
            let connection = laravel::db::default_connection().unwrap();
            let _ = connection
                .query("SELECT pg_terminate_backend(pg_backend_pid())")
                .statement()
                .await;
            assert_eq!(scalar(COUNT).await, "1");
            let failed: laravel::Result<()> = laravel::db::transaction(async |tx| {
                tx.query("SELECT 1 / 0").statement().await.map(drop)
            })
            .await;
            assert!(failed.is_err());
            assert_eq!(scalar(COUNT).await, "1");
        })
        .await
        .unwrap();
    })
    .await;
}

/// With a central role that policies don't apply to, they hold on tenants' connections only: work
/// that names the central connection reads every tenant's rows.
#[laravel::test(app = bypassing_app)]
async fn known_limit_a_central_role_that_bypasses_policies_reads_every_row(_app: Application) {
    if driver() != TestDriver::Postgres || superuser_url().is_none() {
        return;
    }
    let Some(url) = database_url("r12_rls_bypassing") else {
        return;
    };
    with_database(&url, &central("bypassing"), async {
        execute(&format!(
            "GRANT ALL ON SCHEMA public TO {}",
            url::Url::parse(&url).unwrap().username()
        ))
        .await;
        posts().await;
        execute("GRANT SELECT ON r12_posts TO PUBLIC").await;
        tenancy::run(&team("acme"), async {
            assert_eq!(scalar(COUNT).await, "1");
            let lost = laravel::task::spawn(async { scalar(COUNT).await });
            assert_eq!(lost.await.unwrap(), "1");
            let central = laravel::db::connection(CENTRAL).unwrap();
            let rows = central.query(COUNT).scalar::<i64>().await.unwrap();
            assert_eq!(rows, Some(2));
        })
        .await
        .unwrap();
        // The suite's own role may not end a superuser's session to drop the database.
        laravel::db::manager().disconnect(CENTRAL);
        laravel::db::manager().disconnect("rows");
    })
    .await;
}
