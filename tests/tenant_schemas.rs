//! Tenants with a PostgreSQL schema in the central database (`Isolation::Schema`), beside tenants
//! with databases: one set of calls and commands makes, migrates and drops both, and with a role
//! per tenant the server itself keeps each in its schema. The other drivers refuse one.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use laravel::Application;
use laravel::db::Transaction;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::database::TenantDatabaseManager as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::{IdentityWrite, TenantFinder};
use laravel_rust_tenancy::{
    Isolation, StoredIdentity, TenancyError, Tenant, TenantKey, Tenants, tenancy, tenant_migration,
};

use support::{
    PREFIX, TestDriver, driver, execute, process_key, scalar, url_or_unreachable, with_cleanup,
    with_database, with_database_name,
};

/// A schema dump, which names `public`: a database is made from it, a schema by the migrations.
const DUMP: &str = r#"-- laravel-rust-tenancy schema dump {"format":1,"driver":"PostgreSQL","migrations":["2026_01_01_000001_notes"]}
CREATE TABLE public.notes (id BIGSERIAL PRIMARY KEY, body TEXT);
"#;

const ROLE_PREFIX: &str = "tenancy_test_y";

#[derive(Clone, Debug)]
struct Shop {
    key: String,
    isolation: Isolation,
    identity: Option<String>,
    tracked: bool,
}

impl Tenant for Shop {
    fn tenant_key(&self) -> String {
        self.key.clone()
    }

    fn isolation(&self) -> Isolation {
        self.isolation
    }

    fn database_identity(&self) -> StoredIdentity {
        if self.tracked {
            StoredIdentity::from_column(self.identity.clone())
        } else {
            StoredIdentity::Untracked
        }
    }
}

static ROWS: LazyLock<Mutex<BTreeMap<String, Shop>>> = LazyLock::new(Mutex::default);

fn rows() -> MutexGuard<'static, BTreeMap<String, Shop>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn add(key: &str, isolation: Isolation) -> Shop {
    let shop = Shop {
        key: key.to_owned(),
        isolation,
        identity: None,
        tracked: true,
    };
    rows().insert(key.to_owned(), shop.clone());
    shop
}

fn load(key: &str) -> Shop {
    rows()[key].clone()
}

/// The tenants of one test, whose keys all hold this.
struct Shops(String);

impl TenantFinder for Shops {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Ok(rows().get(key.as_str()).cloned())
    }

    async fn chunk(
        &self,
        after: Option<&TenantKey>,
        limit: NonZeroUsize,
    ) -> laravel::Result<Vec<Shop>> {
        Ok(rows()
            .iter()
            .filter(|(key, _)| key.contains(&self.0))
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(|(_, shop)| shop.clone())
            .collect())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        Ok(match rows().get_mut(key.as_str()) {
            Some(row) if row.identity.as_deref() == expected => {
                row.identity = identity;
                IdentityWrite::Written
            }
            _ => IdentityWrite::Conflict,
        })
    }
}

/// The same tenants, by a finder that can't list them.
struct Unlisted;

impl TenantFinder for Unlisted {
    type Tenant = Shop;

    async fn find(&self, key: &TenantKey) -> laravel::Result<Option<Shop>> {
        Ok(rows().get(key.as_str()).cloned())
    }

    async fn store_database_identity(
        &self,
        key: &TenantKey,
        expected: Option<&str>,
        identity: Option<String>,
    ) -> laravel::Result<IdentityWrite> {
        Shops(String::new())
            .store_database_identity(key, expected, identity)
            .await
    }
}

async fn notes(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let id = match driver() {
        TestDriver::Postgres => "BIGSERIAL",
        _ => "BIGINT",
    };
    tx.query(support::q(&format!(
        "CREATE TABLE notes (id {id} PRIMARY KEY, body TEXT)"
    )))
    .statement()
    .await?;
    Ok(())
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(label))
}

fn app_named(label: &'static str, roles: bool) -> Application {
    let url = url_or_unreachable();
    support::database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.tenant_database_users = roles;
            config.tenant_user_prefix = ROLE_PREFIX.into();
            config.postgres_extension_schemas = vec!["shared_ext".into()];
        },
    )
    .replace_env(laravel::config::Env::from_iter([
        ("APP_ENV", "testing"),
        (
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        ),
    ]))
    .with_migrations(laravel_rust_tenancy::tenant_users::migrations())
    .with_services(move |app| {
        app.instance(Tenants::new(Shops(format!("{label}_t"))));
        app.instance(
            TenantMigrations::new()
                .add("2026_01_01_000001_notes", tenant_migration!(notes))
                .with_schema_dump(DUMP),
        );
    })
    .create()
}

fn plain_app() -> Application {
    app_named("sch", false)
}

fn roles_app() -> Application {
    app_named("scr", driver() == TestDriver::Postgres)
}

async fn service() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn within<T: Send>(key: &str, work: impl Future<Output = T> + Send) -> laravel::Result<T> {
    Box::pin(tenancy::run(&load(key), work)).await
}

/// What the tenant with `key` is told when it runs `sql`.
async fn told(key: &str, sql: &str) -> String {
    let result = within(key, async { support::query(sql).statement().await }).await;
    match result {
        Ok(Ok(_)) => panic!("`{sql}` ran"),
        Ok(Err(error)) => format!("{error} {}", support::server_message(&error)),
        Err(error) => panic!("not entered: {error}"),
    }
}

/// The doctor finds nothing about the tenants with `keys`, or their roles. Other tests' databases on
/// the server may be orphans to it.
async fn quiet_doctor(app: &Application, keys: &[String]) {
    let report = app.command("tenants:doctor").await;
    for named in keys.iter().map(String::as_str).chain([ROLE_PREFIX]) {
        report.assert_output_missing(named);
    }
}

async fn on_central(sql: &str) {
    let connection = laravel::db::connection(support::CENTRAL).unwrap();
    connection.query(support::q(sql)).statement().await.unwrap();
}

/// What an extension would put in a schema of its own.
async fn extension() {
    on_central("CREATE SCHEMA shared_ext").await;
    on_central(
        "CREATE FUNCTION shared_ext.shout(text) RETURNS text LANGUAGE sql \
         AS $$ SELECT upper($1) || '!' $$",
    )
    .await;
}

async fn in_central(sql: &str) -> String {
    let connection = laravel::db::connection(support::CENTRAL).unwrap();
    connection
        .query(support::q(sql))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

#[laravel::test(app = plain_app)]
async fn schemas_and_databases_are_made_migrated_and_dropped_together(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let url = url_or_unreachable();
    let keys: Vec<String> = ["sch_ta", "sch_tb", "sch_tc"].map(process_key).to_vec();
    let [a, b, c] = [&keys[0], &keys[1], &keys[2]];
    with_database(&url, &central("sch"), async {
        with_cleanup(&url, &keys, async {
            let tenants = service().await;
            // A central table of the same name, which no tenant may reach by accident.
            on_central("CREATE TABLE public.notes (id int, body text)").await;
            extension().await;
            add(a, Isolation::Schema);
            add(b, Isolation::Schema);
            add(c, Isolation::Database);
            tenants.provision(&load(a)).await.unwrap();
            // The rest by command, the schema and the database in one run, then nothing is left.
            app.command("tenants:create-database --migrate")
                .await
                .assert_successful();
            app.command("tenants:migrate --concurrency=3")
                .await
                .assert_successful();
            assert!(keys.iter().all(|key| load(key).identity.is_some()));

            for key in [a, b, c] {
                within(
                    key,
                    execute(&format!("INSERT INTO notes (body) VALUES ('{key}')")),
                )
                .await
                .unwrap();
            }
            for key in [a, b, c] {
                let seen = within(key, scalar("SELECT string_agg(body, ',') FROM notes")).await;
                assert_eq!(&seen.unwrap(), key);
            }
            let place = "SELECT current_database()::text || '.' || current_schema()::text";
            assert_eq!(
                within(a, scalar(place)).await.unwrap(),
                format!("{}.{PREFIX}{a}", central("sch"))
            );
            assert_eq!(
                within(c, scalar(place)).await.unwrap(),
                format!("{PREFIX}{c}.public")
            );
            assert_eq!(within(a, scalar("SELECT shout('a')")).await.unwrap(), "A!");
            // The package's tables and the migrations' are in the schema, none in `public`.
            assert_eq!(
                in_central(&format!(
                    "SELECT string_agg(tablename, ',' ORDER BY tablename) FROM pg_tables \
                     WHERE schemaname = '{PREFIX}{a}'"
                ))
                .await,
                "notes,tenant_migrations,tenant_provisioning"
            );
            assert_eq!(
                in_central("SELECT count(*)::text FROM public.notes").await,
                "0"
            );

            // A table it lacks is an error, not the central one, and it can't name another schema.
            within(a, execute("DROP TABLE notes")).await.unwrap();
            assert!(
                told(a, "SELECT * FROM notes")
                    .await
                    .contains("does not exist")
            );
            for sql in [
                "SELECT * FROM public.notes".to_owned(),
                format!("SELECT * FROM \"{PREFIX}{b}\".notes"),
                "SET search_path TO public".to_owned(),
            ] {
                let error = told(a, &sql).await;
                assert!(error.contains("schema"), "{sql}: {error}");
            }

            // Maintenance, usage and fresh migrations work on the schema.
            app.command(&format!("tenants:down --tenant={a}"))
                .await
                .assert_successful();
            app.command(&format!("tenants:up --tenant={a}"))
                .await
                .assert_successful();
            app.command(&format!("tenants:usage --tenant={a}"))
                .await
                .assert_successful()
                .assert_output_contains("KiB");
            app.command(&format!("tenants:migrate-fresh --tenant={a} --force"))
                .await
                .assert_successful();
            assert_eq!(
                within(a, scalar("SELECT count(*)::text FROM notes"))
                    .await
                    .unwrap(),
                "0"
            );
            app.command(&format!("tenants:backup --tenant={a}"))
                .await
                .assert_failed();

            // Nobody owns the schema of a tenant that's gone: the doctor says so, and the next
            // tenant with its key isn't given it.
            quiet_doctor(&app, &keys).await;
            rows().remove(a.as_str());
            app.command("tenants:doctor")
                .await
                .assert_failed()
                .assert_output_contains(&format!("schema {PREFIX}{a}"));
            add(a, Isolation::Schema);
            let error = tenants.provision(&load(a)).await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(TenancyError::DatabaseExists { .. })
                ),
                "{error}"
            );
            rows().remove(a.as_str());
            app.command(&format!(
                "tenants:drop-database --tenant={a} --orphan --schema --force"
            ))
            .await
            .assert_successful();

            tenants.deprovision(&load(b)).await.unwrap();
            tenants.deprovision(&load(c)).await.unwrap();
            assert_eq!(
                in_central(&format!(
                    "SELECT count(*)::text FROM pg_namespace WHERE starts_with(nspname, '{PREFIX}')"
                ))
                .await,
                "0"
            );
            assert!([b, c].iter().all(|key| load(key).identity.is_none()));
            quiet_doctor(&app, &keys).await;

            // A tenant whose schema became a database is given a database of its own.
            add(b, Isolation::Schema);
            tenants.provision(&load(b)).await.unwrap();
            within(b, scalar("SELECT 1::text")).await.unwrap();
            tenants.deprovision(&load(b)).await.unwrap();
            add(b, Isolation::Database);
            tenants.provision(&load(b)).await.unwrap();
            assert_eq!(
                within(b, scalar(place)).await.unwrap(),
                format!("{PREFIX}{b}.public")
            );
            tenants.deprovision(&load(b)).await.unwrap();
        })
        .await;
    })
    .await;
}

#[laravel::test(app = roles_app)]
async fn a_role_per_schema_reaches_only_its_schema(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    let url = url_or_unreachable();
    let keys: Vec<String> = ["scr_ta", "scr_tb", "scr_tc"].map(process_key).to_vec();
    let [a, b, c] = [&keys[0], &keys[1], &keys[2]];
    with_database(&url, &central("scr"), async {
        app.command("migrate").await.assert_successful();
        with_cleanup(&url, &keys, async {
            let tenants = service().await;
            extension().await;
            add(a, Isolation::Schema);
            add(b, Isolation::Schema);
            add(c, Isolation::Database);

            // Nothing could tell whose the schema is.
            let error = Tenants::new(Unlisted)
                .provision(&load(a))
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("chunk"), "{error:#}");
            assert_eq!(load(a).identity, None);

            // At once: both change who may use the central database.
            let (first, second) = (load(a), load(b));
            let made =
                futures_util::future::join(tenants.provision(&first), tenants.provision(&second));
            let (first, second) = Box::pin(made).await;
            first.unwrap();
            second.unwrap();
            tenants.provision(&load(c)).await.unwrap();
            for _ in 0..5 {
                let granted = futures_util::future::join_all([a, b].map(|key| {
                    let app = &app;
                    async move {
                        app.command(&format!("tenants:db-users --tenant={key}"))
                            .await
                    }
                }));
                for granted in Box::pin(granted).await {
                    granted.assert_successful();
                }
            }
            for key in [a, b, c] {
                within(
                    key,
                    execute(&format!("INSERT INTO notes (body) VALUES ('{key}')")),
                )
                .await
                .unwrap();
            }
            let who = "SELECT session_user::text";
            assert_eq!(within(a, scalar("SELECT shout('a')")).await.unwrap(), "A!");
            let role = within(a, scalar(who)).await.unwrap();
            assert!(role.starts_with(ROLE_PREFIX), "{role}");
            assert_ne!(within(b, scalar(who)).await.unwrap(), role);

            // The server refuses what the backstop can't read, and the tenant's own DDL.
            for sql in [
                format!("DO $$ BEGIN EXECUTE 'SELECT * FROM ' || '\"{PREFIX}{b}\".notes'; END $$"),
                "DO $$ BEGIN EXECUTE 'SELECT * FROM ' || 'public.tenant_database_users'; END $$"
                    .to_owned(),
                "CREATE TABLE more (id int)".to_owned(),
                "UPDATE tenant_provisioning SET status = 'ready'".to_owned(),
                "SELECT * FROM tenant_migrations".to_owned(),
            ] {
                let error = told(a, &sql).await;
                assert!(error.contains("permission denied"), "{sql}: {error}");
            }

            // A routine that runs as the owner of the central tables may not look them up.
            let leak = format!("\"{PREFIX}{a}\".leak()");
            on_central(&format!(
                "CREATE FUNCTION {leak} RETURNS bigint LANGUAGE sql SECURITY DEFINER \
                 SET search_path = public, pg_temp AS 'SELECT count(*) FROM pg_class'"
            ))
            .await;
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_failed()
                .assert_error_output_contains("central tables");
            assert!(told(a, "SELECT leak()").await.contains("permission denied"));
            on_central(&format!(
                "ALTER FUNCTION {leak} SET search_path = \"{PREFIX}{a}\", pg_temp"
            ))
            .await;
            app.command(&format!("tenants:db-users --tenant={a}"))
                .await
                .assert_successful();

            // Said to have the other kind, it isn't made anew or forgotten.
            for (key, other) in [(a, Isolation::Database), (c, Isolation::Schema)] {
                let was = load(key);
                rows().get_mut(key).unwrap().isolation = other;
                for error in [
                    tenants.provision(&load(key)).await.unwrap_err(),
                    tenants.deprovision(&load(key)).await.unwrap_err(),
                ] {
                    assert!(format!("{error:#}").contains("isolation"), "{error:#}");
                }
                assert_eq!(load(key).identity, was.identity);
                rows().insert(key.clone(), was);
            }

            // Rotated, checked and dropped like a database's.
            app.command("tenants:db-users --rotate")
                .await
                .assert_successful();
            assert_ne!(within(a, scalar(who)).await.unwrap(), role);
            app.command("tenants:db-users").await.assert_successful();
            quiet_doctor(&app, &keys).await;
            for key in [a, b, c] {
                assert_eq!(
                    &within(key, scalar("SELECT body FROM notes")).await.unwrap(),
                    key
                );
                tenants.deprovision(&load(key)).await.unwrap();
            }
            assert_eq!(
                in_central(&format!(
                    "SELECT count(*)::text FROM pg_roles WHERE starts_with(rolname, '{}')",
                    role.trim_end_matches("_1").trim_end_matches("_2")
                ))
                .await,
                "0"
            );
            quiet_doctor(&app, &keys).await;
        })
        .await;
    })
    .await;
}

/// What can't have a schema is refused before anything is made.
#[laravel::test(app = plain_app)]
async fn tenants_that_cant_have_a_schema_are_refused() {
    let mut shop = add(&process_key("sch_tx"), Isolation::Schema);
    shop.tracked = false;
    rows().remove(&shop.key);
    let error = Box::pin(tenancy::run(&shop, async {})).await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(TenancyError::TenantSchema { .. })
        ),
        "{error}"
    );
    let why = match driver() {
        TestDriver::Postgres => "database_identity",
        _ => "only PostgreSQL",
    };
    assert!(error.to_string().contains(why), "{error}");
    let manager = laravel_rust_tenancy::database::AnyDatabaseManager::from_config();
    if let (Ok(manager), TestDriver::Sqlite) = (manager, driver()) {
        assert!(
            !manager
                .exists(&format!("{PREFIX}{}", shop.key))
                .await
                .unwrap()
        );
    }
}
