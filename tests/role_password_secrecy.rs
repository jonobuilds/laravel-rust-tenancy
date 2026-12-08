//! A tenant role's password never leaves the package except to the server, in either
//! `tenant_user_passwords` mode (0.2.0-beta.8): not in `tracing` output (the package's, or
//! `SQLx`'s statement log, which would hold `PASSWORD '…'`), not in an error, not in a command's
//! output. Each test provisions two tenants, rotates, repairs a changed password and restores a
//! missing role, capturing every event and span field at every level, and fails if a password,
//! a verifier or a `PASSWORD '` clause shows up.
//!
//! Needs `TENANCY_TEST_ROLES_URL` (PostgreSQL 16+, `CREATEDB` and `CREATEROLE`) and
//! `TENANCY_TEST_POSTGRES_SUPERUSER_URL` (to change a password behind the package's back).

#![allow(
    clippy::unused_async,
    clippy::format_push_string,
    clippy::large_futures,
    clippy::too_many_lines,
    missing_docs
)]

mod support;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use laravel::Application;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::testing::MakesConsoleRequests as _;
use laravel_rust_tenancy::migrations::TenantMigrations;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::{Tenant, TenantKey, TenantUserPasswords, Tenants, tenant_migration};
use support::{PREFIX, TestDriver, database_builder_on, driver, process_key, with_database_name};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

const ROLE_PREFIX: &str = "tenancy_test_u";
const ROLES_VAR: &str = "TENANCY_TEST_ROLES_URL";
const SUPERUSER_VAR: &str = "TENANCY_TEST_POSTGRES_SUPERUSER_URL";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// A subscriber that writes down everything: every event's and span's target and fields. --------

#[derive(Default)]
struct Capture {
    next: AtomicU64,
    text: Mutex<String>,
    statements: AtomicU64,
}

struct Writer<'a>(&'a mut String);

impl Visit for Writer<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push_str(&format!(" {}={value}", field.name()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl Capture {
    fn write(&self, metadata: &Metadata<'_>, visit: impl FnOnce(&mut Writer<'_>)) {
        let mut text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        text.push_str(&format!("\n[{} {}]", metadata.level(), metadata.target()));
        visit(&mut Writer(&mut text));
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        self.write(attributes.metadata(), |writer| attributes.record(writer));
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn record(&self, _span: &Id, values: &Record<'_>) {
        let mut text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        values.record(&mut Writer(&mut text));
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if event.metadata().target().starts_with("sqlx") {
            self.statements.fetch_add(1, Ordering::Relaxed);
        }
        self.write(event.metadata(), |writer| event.record(writer));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

// The application. --------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Team(String);

impl Tenant for Team {
    fn tenant_key(&self) -> String {
        self.0.clone()
    }
}

async fn create_notes(tx: &mut laravel::db::AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(support::q(
        "CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT NOT NULL)",
    ))
    .statement()
    .await?;
    Ok(())
}

fn url(var: &str, test: &str) -> Option<String> {
    if driver() != TestDriver::Postgres {
        return None;
    }
    match std::env::var(var) {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var("CI").as_deref() == Ok("true") => {
            panic!("{var} must be set when CI=true; `{test}` needs it")
        }
        _ => {
            eprintln!("SKIPPED {test}: set {var}");
            None
        }
    }
}

fn central_for(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("sec_{label}")))
}

fn app_for(label: &'static str, mode: TenantUserPasswords) -> Application {
    let url = std::env::var(ROLES_VAR)
        .ok()
        .filter(|url| !url.is_empty() && driver() == TestDriver::Postgres);
    let on = url.is_some();
    let url = url.unwrap_or_else(support::unreachable_url);
    database_builder_on(
        &url,
        &with_database_name(&url, &central_for(label)),
        move |config| {
            config.tenant_database_users = on;
            config.tenant_user_prefix = ROLE_PREFIX.into();
            config.tenant_user_passwords = mode;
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
    .with_services(|app| {
        app.instance(Tenants::new(find_with(|key: TenantKey| async move {
            Ok(Some(Team(key.into())))
        })));
        app.instance(TenantMigrations::new().add(
            "2026_12_08_000001_create_notes",
            tenant_migration!(create_notes),
        ));
    })
    .create()
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

async fn central_text(sql: String) -> String {
    laravel::db::connection(support::CENTRAL)
        .unwrap()
        .query(AssertSqlSafe(sql))
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap_or_default()
}

async fn stored_login(key: &str) -> String {
    central_text(format!(
        "SELECT username FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await
}

async fn stored_password(key: &str) -> String {
    let encrypted = central_text(format!(
        "SELECT password FROM tenant_database_users WHERE tenant_key = '{key}'"
    ))
    .await;
    laravel::crypt::decrypt_string(&encrypted).unwrap()
}

/// `role` logging in to `database` with `password`: `Err` holds the server's message.
async fn login(url: &str, database: &str, role: &str, password: &str) -> Result<(), String> {
    use laravel::db::sqlx::Connection as _;
    let mut parsed = url::Url::parse(&with_database_name(url, database)).unwrap();
    parsed.set_username(role).unwrap();
    parsed.set_password(Some(password)).unwrap();
    match laravel::db::sqlx::PgConnection::connect(parsed.as_str()).await {
        Ok(connection) => {
            let _ = connection.close().await;
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn as_superuser(url: &str, sql: String) {
    use laravel::db::sqlx::{ConnectOptions as _, Connection as _};
    // Statement logging off: this is the test's own `ALTER ROLE … PASSWORD`, not the package's.
    let options: laravel::db::sqlx::postgres::PgConnectOptions = url.parse().unwrap();
    let mut connection =
        laravel::db::sqlx::PgConnection::connect_with(&options.disable_statement_logging())
            .await
            .unwrap();
    laravel::db::sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut connection)
        .await
        .unwrap();
    let _ = connection.close().await;
}

/// Run the whole flow in `mode` and check nothing leaked.
async fn nothing_leaks(app: &Application, label: &'static str, _mode: TenantUserPasswords) {
    let test = "nothing_leaks";
    let (Some(url), Some(superuser)) = (url(ROLES_VAR, test), url(SUPERUSER_VAR, test)) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let a = process_key(&format!("seca{label}"));
    let b = process_key(&format!("secb{label}"));
    support::with_database(&url, &central_for(label), async {
        app.command("migrate").await.assert_successful();
        support::with_cleanup(&url, &[a.clone(), b.clone()], async {
            let capture = Arc::new(Capture::default());
            let mut said = String::new();
            let mut passwords = Vec::new();
            {
                let _default = tracing::subscriber::set_default(Arc::clone(&capture));

                tenants().await.provision(&Team(a.clone())).await.unwrap();
                tenants().await.provision(&Team(b.clone())).await.unwrap();
                passwords.push(stored_password(&a).await);
                passwords.push(stored_password(&b).await);
                let a_db = format!("{PREFIX}{a}");
                let b_db = format!("{PREFIX}{b}");
                login(&url, &a_db, &stored_login(&a).await, &passwords[0])
                    .await
                    .unwrap();
                // A's role doesn't reach B's database.
                let crossed = login(&url, &b_db, &stored_login(&a).await, &passwords[0]).await;
                assert!(
                    crossed
                        .as_ref()
                        .is_err_and(|error| error.contains("permission denied")),
                    "{crossed:?}"
                );

                // Rotate: the other login role gets a new password.
                let rotated = app
                    .command(&format!("tenants:db-users --rotate --tenant={a}"))
                    .await;
                said.push_str(rotated.output());
                said.push_str(rotated.error_output());
                rotated.assert_successful();
                passwords.push(stored_password(&a).await);
                login(
                    &url,
                    &a_db,
                    &stored_login(&a).await,
                    passwords.last().unwrap(),
                )
                .await
                .unwrap();

                // Changed behind the package's back: `--rotate --repair` sets a new one.
                as_superuser(
                    &superuser,
                    format!(
                        "ALTER ROLE \"{}\" PASSWORD 'ChangedBehindTheBack42'",
                        stored_login(&a).await
                    ),
                )
                .await;
                passwords.push("ChangedBehindTheBack42".to_owned());
                let repaired = app
                    .command(&format!("tenants:db-users --rotate --repair --tenant={a}"))
                    .await;
                said.push_str(repaired.output());
                said.push_str(repaired.error_output());
                repaired.assert_successful();
                passwords.push(stored_password(&a).await);
                login(
                    &url,
                    &a_db,
                    &stored_login(&a).await,
                    passwords.last().unwrap(),
                )
                .await
                .unwrap();

                // B's login role is gone: `tenants:db-users` restores it with a new password.
                let b_login = stored_login(&b).await;
                as_superuser(&superuser, format!("DROP ROLE \"{b_login}\"")).await;
                let doctor = app.command("tenants:doctor").await;
                said.push_str(doctor.output());
                said.push_str(doctor.error_output());
                let restored = app.command(&format!("tenants:db-users --tenant={b}")).await;
                said.push_str(restored.output());
                said.push_str(restored.error_output());
                restored.assert_successful();
                passwords.push(stored_password(&b).await);
                login(
                    &url,
                    &b_db,
                    &stored_login(&b).await,
                    passwords.last().unwrap(),
                )
                .await
                .unwrap();

                // A refusal from the server carries the same redaction: the admin can't create
                // roles for a third tenant.
                let c = process_key(&format!("secc{label}"));
                let admin = central_text("SELECT current_user::text".to_owned()).await;
                as_superuser(&superuser, format!("ALTER ROLE \"{admin}\" NOCREATEROLE")).await;
                let failed = tenants().await.provision(&Team(c.clone())).await;
                as_superuser(&superuser, format!("ALTER ROLE \"{admin}\" CREATEROLE")).await;
                let error = failed.expect_err("no CREATEROLE");
                said.push_str(&format!("{error}\n{error:?}"));
                let _ = tenants().await.deprovision(&Team(c)).await;

                tenants().await.deprovision(&Team(a.clone())).await.unwrap();
                tenants().await.deprovision(&Team(b.clone())).await.unwrap();
            }

            let logged = capture.text.lock().unwrap().clone();
            assert!(
                capture.statements.load(Ordering::Relaxed) > 0,
                "the capture saw no SQLx statement events, so it proves nothing"
            );
            for (place, text) in [("tracing", &logged), ("output and errors", &said)] {
                for (index, password) in passwords.iter().enumerate() {
                    assert!(
                        !text.contains(password.as_str()),
                        "password #{index} is in the {place}"
                    );
                }
                assert!(
                    !text.contains("SCRAM-SHA-256$"),
                    "a verifier is in the {place}"
                );
                assert!(
                    !text.to_ascii_uppercase().contains("PASSWORD '"),
                    "a PASSWORD clause is in the {place}"
                );
            }
        })
        .await;
    })
    .await;
}

fn plain_app() -> Application {
    app_for("plain", TenantUserPasswords::Plaintext)
}

#[laravel::test(app = plain_app)]
async fn plaintext_passwords_never_leave_the_package(app: Application) {
    nothing_leaks(&app, "plain", TenantUserPasswords::Plaintext).await;
}

fn scram_app() -> Application {
    app_for("scram", TenantUserPasswords::Scram)
}

#[laravel::test(app = scram_app)]
async fn scram_verifiers_never_leave_the_package(app: Application) {
    nothing_leaks(&app, "scram", TenantUserPasswords::Scram).await;
}
