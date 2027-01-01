//! Per-tenant settings: the central `tenant_settings` table read and written inside a tenant's
//! scope, cached per tenant, in both modes, on the driver `TENANCY_TEST_DRIVER` selects. Skips
//! without `TENANCY_TEST_DATABASE_URL`, except on SQLite.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::collections::BTreeMap;

use laravel::Application;
use laravel::testing::MakesConsoleRequests;
use laravel::time::ToSpan as _;
use laravel_rust_tenancy::cache::TenantCache;
use laravel_rust_tenancy::settings;
use laravel_rust_tenancy::{Mode, TenancyError, tenancy};
use serde::{Deserialize, Serialize};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("settings_{label}")))
}

fn keys(label: &str) -> Vec<String> {
    ["a", "b"]
        .map(|tenant| process_key(&format!("set_{label}_{tenant}")))
        .to_vec()
}

fn settings_app(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_migrations(settings::migrations())
    .create()
}

fn database_app() -> Application {
    settings_app(Mode::Database, "db")
}

fn single_app() -> Application {
    settings_app(Mode::SingleDatabase, "single")
}

fn refusals_app() -> Application {
    settings_app(Mode::SingleDatabase, "refuse")
}

fn team(key: &str) -> Team {
    Team(key.to_owned())
}

async fn inside<F: Future>(key: &str, work: F) -> F::Output {
    tenancy::run(&team(key), work).await.unwrap()
}

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Branding {
    colour: String,
    logo: Option<String>,
}

/// What both modes must do: each tenant sees only its own settings, typed, and the helpers fall
/// back to the configuration.
#[allow(clippy::too_many_lines)]
async fn settings_belong_to_their_tenant(a: &str, b: &str) {
    let default_name = laravel::config().app.name.clone();
    let default_from = laravel::config().mail.from.clone();

    // Nothing set: the configured values.
    inside(a, async {
        assert_eq!(
            settings::get::<String>("invoice.footer").await.unwrap(),
            None
        );
        assert_eq!(
            settings::get_or("invoice.reminders", 3_u32).await.unwrap(),
            3
        );
        assert_eq!(settings::app_name().await.unwrap(), default_name);
        assert_eq!(settings::mail_from().await.unwrap(), default_from);
    })
    .await;

    // Set in a: typed values, round-tripped.
    inside(a, async {
        settings::set("invoice.footer", "Thanks, from A")
            .unwrap()
            .await
            .unwrap();
        settings::set("invoice.reminders", &5_u32)
            .unwrap()
            .await
            .unwrap();
        let branding = Branding {
            colour: "#123456".into(),
            logo: None,
        };
        settings::set("branding", &branding).unwrap().await.unwrap();
        settings::set_app_name("A Portal").await.unwrap();
        settings::set_mail_from("billing@a.test", Some("A Billing"))
            .await
            .unwrap();

        assert_eq!(
            settings::get::<String>("invoice.footer")
                .await
                .unwrap()
                .as_deref(),
            Some("Thanks, from A")
        );
        assert_eq!(
            settings::get_or("invoice.reminders", 3_u32).await.unwrap(),
            5
        );
        assert_eq!(
            settings::get::<Branding>("branding").await.unwrap(),
            Some(branding)
        );
        assert_eq!(settings::app_name().await.unwrap(), "A Portal");
        let from = settings::mail_from().await.unwrap();
        assert_eq!(
            (from.email(), from.name()),
            ("billing@a.test", Some("A Billing"))
        );

        // The wrong type is an error, not a silent default.
        let error = settings::get::<u32>("invoice.footer").await.unwrap_err();
        assert!(
            is(&error, |e| matches!(e, TenancyError::InvalidSetting { .. })),
            "{error}"
        );

        // Overwritten in place.
        settings::set("invoice.footer", "Thanks again")
            .unwrap()
            .await
            .unwrap();
        assert_eq!(
            settings::get::<String>("invoice.footer")
                .await
                .unwrap()
                .as_deref(),
            Some("Thanks again")
        );

        // Without a sender name, the tenant's app name.
        settings::set_mail_from("hello@a.test", None).await.unwrap();
        let from = settings::mail_from().await.unwrap();
        assert_eq!(
            (from.email(), from.name()),
            ("hello@a.test", Some("A Portal"))
        );
    })
    .await;

    // b sees none of a's settings, and keeps its own under the same name.
    inside(b, async {
        assert_eq!(
            settings::get::<String>("invoice.footer").await.unwrap(),
            None
        );
        assert_eq!(settings::all().await.unwrap(), BTreeMap::new());
        assert_eq!(settings::app_name().await.unwrap(), default_name);
        assert_eq!(settings::mail_from().await.unwrap(), default_from);
        settings::set("invoice.footer", "From B")
            .unwrap()
            .await
            .unwrap();
    })
    .await;
    inside(a, async {
        assert_eq!(
            settings::get::<String>("invoice.footer")
                .await
                .unwrap()
                .as_deref(),
            Some("Thanks again")
        );
        let all = settings::all().await.unwrap();
        assert_eq!(
            all.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "app.name",
                "branding",
                "invoice.footer",
                "invoice.reminders",
                "mail.from.address"
            ]
        );

        // Forgetting one, then all.
        assert!(settings::forget("invoice.footer").await.unwrap());
        assert!(!settings::forget("invoice.footer").await.unwrap());
        assert_eq!(
            settings::get::<String>("invoice.footer").await.unwrap(),
            None
        );
        assert_eq!(settings::forget_all().await.unwrap(), 4);
        assert_eq!(settings::all().await.unwrap(), BTreeMap::new());
    })
    .await;
    inside(b, async {
        assert_eq!(
            settings::get::<String>("invoice.footer")
                .await
                .unwrap()
                .as_deref(),
            Some("From B")
        );
    })
    .await;
}

/// The cache: a direct edit stays cached, a write through the module is seen at once, and a map
/// cached under an old version is never read again.
async fn reads_are_cached_and_writes_are_seen(a: &str) {
    inside(a, async {
        settings::set("plan", "basic").unwrap().await.unwrap();
        assert_eq!(
            settings::get::<String>("plan").await.unwrap().as_deref(),
            Some("basic")
        );
    })
    .await;
    // Changed in the table, past the module: still the cached value.
    let key = a.to_owned();
    tenancy::central(async move {
        execute(&format!(
            "UPDATE tenant_settings SET value = '\"pro\"' WHERE tenant_key = '{key}' AND name = 'plan'"
        ))
        .await;
    })
    .await;
    inside(a, async {
        assert_eq!(
            settings::get::<String>("plan").await.unwrap().as_deref(),
            Some("basic")
        );
        // A reader that loaded the table before a write caches what it read under the version it
        // saw. Simulate it: remember the current version's key and map.
        let cache = TenantCache::default_store().unwrap();
        let old: String = cache
            .get("tenancy:settings:version")
            .await
            .unwrap()
            .expect("a version after the first write");
        let stale: BTreeMap<String, String> =
            BTreeMap::from([("plan".to_owned(), "\"stale\"".to_owned())]);

        // A write through the module is seen at once...
        settings::set("plan", "enterprise").unwrap().await.unwrap();
        // ...even if the slow reader now caches its old map under the version it saw.
        cache
            .put(&format!("tenancy:settings:{old}"), &stale, 5.minutes())
            .await
            .unwrap();
        assert_eq!(
            settings::get::<String>("plan").await.unwrap().as_deref(),
            Some("enterprise")
        );
        settings::forget_all().await.unwrap();
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn settings_in_one_shared_database(app: Application) {
    let Some(url) = database_url("settings_in_one_shared_database") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        let [a, b] = [keys("single")[0].clone(), keys("single")[1].clone()];
        settings_belong_to_their_tenant(&a, &b).await;
        reads_are_cached_and_writes_are_seen(&a).await;
    })
    .await;
}

#[laravel::test(app = database_app)]
async fn settings_with_a_database_per_tenant(app: Application) {
    let Some(url) = database_url("settings_with_a_database_per_tenant") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        with_keys(&url, keys("db"), |teams| async move {
            let (a, b) = (teams[0].0.clone(), teams[1].0.clone());
            settings_belong_to_their_tenant(&a, &b).await;
            reads_are_cached_and_writes_are_seen(&a).await;
        })
        .await;
    })
    .await;
}

#[laravel::test(app = refusals_app)]
async fn settings_refuse_what_they_cant_do_safely(app: Application) {
    let Some(url) = database_url("settings_refuse_what_they_cant_do_safely") else {
        return;
    };
    with_database(&url, &central("refuse"), async {
        app.command("migrate").await.assert_successful();
        let a = keys("refuse")[0].clone();

        // Outside a tenant scope, nothing is read or written.
        let no_tenant = |error: laravel::Error| {
            assert!(
                is(&error, |e| matches!(e, TenancyError::NoTenant)),
                "{error}"
            );
        };
        no_tenant(settings::get::<String>("x").await.unwrap_err());
        no_tenant(settings::get_or("x", 1).await.unwrap_err());
        no_tenant(settings::all().await.unwrap_err());
        no_tenant(settings::set("x", "y").err().expect("refused"));
        no_tenant(settings::forget("x").await.unwrap_err());
        no_tenant(settings::forget_all().await.unwrap_err());
        no_tenant(settings::app_name().await.unwrap_err());
        no_tenant(settings::mail_from().await.unwrap_err());
        no_tenant(settings::set_app_name("X").await.unwrap_err());
        no_tenant(settings::set_mail_from("a@x.test", None).await.unwrap_err());
        assert_eq!(
            support::scalar("SELECT COUNT(*) FROM tenant_settings").await,
            "0"
        );

        inside(&a, async {
            let invalid = |error: laravel::Error| {
                assert!(
                    is(&error, |e| matches!(e, TenancyError::InvalidSetting { .. })),
                    "{error}"
                );
            };
            // Bad names and values.
            invalid(settings::set("", "y").err().expect("refused"));
            invalid(settings::set(&"n".repeat(192), "y").err().expect("refused"));
            invalid(settings::set("a\nb", "y").err().expect("refused"));
            invalid(
                settings::set("big", &"x".repeat(60_001))
                    .err()
                    .expect("refused"),
            );
            // Header injection through the sender or app name.
            invalid(
                settings::set_mail_from("a@x.test\r\nBcc: all@evil.test", None)
                    .await
                    .unwrap_err(),
            );
            invalid(
                settings::set_mail_from("a@x.test", Some("A\r\nBcc: all@evil.test"))
                    .await
                    .unwrap_err(),
            );
            invalid(
                settings::set_mail_from("not an address", None)
                    .await
                    .unwrap_err(),
            );
            invalid(settings::set_app_name("A\nB").await.unwrap_err());
            // A value with a line break stored past the helpers is refused when read.
            settings::set(
                settings::MAIL_FROM_ADDRESS,
                "a@x.test\r\nBcc: all@evil.test",
            )
            .unwrap()
            .await
            .unwrap();
            invalid(settings::mail_from().await.unwrap_err());
            settings::forget_all().await.unwrap();
        })
        .await;
        assert_eq!(
            support::scalar("SELECT COUNT(*) FROM tenant_settings").await,
            "0"
        );
    })
    .await;
}

/// A mailable of the application's, with a sender and a reply address of its own.
struct Invoice;

impl laravel::mail::Mailable for Invoice {
    fn build(&self) -> laravel::Result<laravel::mail::Message> {
        Ok(laravel::mail::Message::new()
            .from("app@saas.test")
            .subject("Your invoice")
            .text("Paid."))
    }
}

fn mail_app() -> Application {
    settings_app(Mode::SingleDatabase, "mail")
}

/// `mail::from_tenant`: the tenant's sender and reply address, sent or queued.
#[laravel::test(app = mail_app)]
async fn emails_come_from_the_tenant(app: Application) {
    use laravel_rust_tenancy::mail::{FromTenant, from_tenant};
    let Some(url) = database_url("emails_come_from_the_tenant") else {
        return;
    };
    let keys = keys("mail");
    with_database(&url, &central("mail"), async {
        app.command("migrate").await.assert_successful();
        let mail = laravel::mail::fake();
        inside(&keys[0], async {
            settings::set_mail_from("billing@a.test", Some("A Billing"))
                .await
                .unwrap();
            settings::set_mail_reply_to(Some("help@a.test"))
                .await
                .unwrap();
            assert!(
                settings::set_mail_reply_to(Some("a@x.test\r\nBcc: all@evil.test"))
                    .await
                    .is_err()
            );
            let invoice = from_tenant(Invoice).await.unwrap();
            laravel::mail::to("ada@example.com")
                .queue(invoice)
                .await
                .unwrap();
        })
        .await;
        // Another tenant set nothing: the mailable's own sender stays.
        inside(&keys[1], async {
            assert_eq!(settings::mail_reply_to().await.unwrap(), None);
            let invoice = from_tenant(Invoice).await.unwrap();
            laravel::mail::to("bob@example.com")
                .send(invoice)
                .await
                .unwrap();
        })
        .await;
        mail.assert_queued_where::<FromTenant<Invoice>>(|email| {
            email.from().email() == "billing@a.test"
                && email.from().name() == Some("A Billing")
                && email
                    .reply_to()
                    .iter()
                    .any(|to| to.email() == "help@a.test")
        });
        mail.assert_sent_where::<FromTenant<Invoice>>(|email| {
            email.from().email() == "app@saas.test" && email.reply_to().is_empty()
        });
        assert!(from_tenant(Invoice).await.is_err(), "no tenant");
        inside(&keys[0], async {
            settings::set_mail_reply_to(None).await.unwrap();
            assert_eq!(settings::mail_reply_to().await.unwrap(), None);
        })
        .await;
    })
    .await;
}
