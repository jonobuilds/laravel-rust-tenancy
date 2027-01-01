//! Resource syncing: a central `accounts` row copied into each tenant that uses it, in both
//! modes, on the driver `TENANCY_TEST_DRIVER` selects. Skips without
//! `TENANCY_TEST_DATABASE_URL`, except on SQLite.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(clippy::unused_async, clippy::large_futures, missing_docs)]

mod support;

use std::num::NonZeroUsize;
use std::sync::Arc;

use laravel::Application;
use laravel::model::model;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::syncing::{self, SyncedResource, SyncedResources, SyncsBack};
use laravel_rust_tenancy::{
    Mode, TenancyError, TenantKey, Tenants, belongs_to_tenant, tenancy, tenant_model,
};
use support::{
    PREFIX, Team, database_builder_on, database_url, execute, process_key, url_or_unreachable,
    with_database, with_database_name, with_keys,
};

/// The central account.
#[model(table = "accounts")]
pub struct Account {
    pub id: i64,
    pub global_id: String,
    pub name: String,
}

async fn find_account(global_id: &str) -> laravel::Result<Option<Account>> {
    let mut rows = Account::query()
        .filter(Account::global_id.eq(global_id.to_owned()))
        .get()
        .await?;
    Ok(rows.pop())
}

/// Each tenant's copy, in its own database.
#[model(table = "members")]
pub struct Member {
    pub id: i64,
    pub global_id: String,
    pub name: String,
}

tenant_model!(Member);

struct Accounts;

impl SyncedResource for Accounts {
    const NAME: &'static str = "accounts";
    type Row = Account;

    async fn find(global_id: &str) -> laravel::Result<Option<Account>> {
        find_account(global_id).await
    }

    async fn save_copy(account: &Account) -> laravel::Result<()> {
        let existing = Member::for_tenant()?
            .filter(Member::global_id.eq(account.global_id.clone()))
            .get()
            .await?;
        match existing.into_iter().next() {
            Some(mut member) => member.update().name(account.name.clone()).await.map(drop),
            None => Member::create()
                .global_id(account.global_id.clone())
                .name(account.name.clone())
                .await
                .map(drop),
        }
    }

    async fn delete_copy(global_id: &str) -> laravel::Result<()> {
        Member::for_tenant()?
            .filter(Member::global_id.eq(global_id.to_owned()))
            .delete()
            .await
            .map(drop)
    }
}

/// Each tenant's copy, in single-database mode: one shared table with a tenant column.
#[model(table = "shared_members", hooks)]
pub struct SharedMember {
    pub id: i64,
    pub tenant_id: String,
    pub global_id: String,
    pub name: String,
}

belongs_to_tenant!(SharedMember, tenant_id);

struct SharedAccounts;

impl SyncedResource for SharedAccounts {
    const NAME: &'static str = "shared_accounts";
    type Row = Account;

    async fn find(global_id: &str) -> laravel::Result<Option<Account>> {
        find_account(global_id).await
    }

    async fn save_copy(account: &Account) -> laravel::Result<()> {
        let existing = SharedMember::for_tenant()?
            .filter(SharedMember::global_id.eq(account.global_id.clone()))
            .get()
            .await?;
        match existing.into_iter().next() {
            Some(mut member) => member.update().name(account.name.clone()).await.map(drop),
            None => SharedMember::create()
                .global_id(account.global_id.clone())
                .name(account.name.clone())
                .await
                .map(drop),
        }
    }

    async fn delete_copy(global_id: &str) -> laravel::Result<()> {
        let copies = SharedMember::for_tenant()?
            .filter(SharedMember::global_id.eq(global_id.to_owned()))
            .get()
            .await?;
        for copy in copies {
            copy.delete().await?;
        }
        Ok(())
    }
}

/// A directory of exactly `keys`.
fn directory(mut keys: Vec<String>) -> Tenants {
    keys.sort();
    let keys = Arc::new(keys);
    let known = Arc::clone(&keys);
    Tenants::new(
        find_with(move |key: TenantKey| {
            let known = Arc::clone(&known);
            async move { Ok(known.contains(&key.to_string()).then(|| Team(key.into()))) }
        })
        .chunk_with(move |after: Option<TenantKey>, limit: NonZeroUsize| {
            let keys = Arc::clone(&keys);
            async move {
                Ok(keys
                    .iter()
                    .filter(|key| {
                        after
                            .as_ref()
                            .is_none_or(|after| key.as_str() > after.as_str())
                    })
                    .take(limit.get())
                    .map(|key| Team(key.clone()))
                    .collect())
            }
        }),
    )
}

fn keys(mode: &str) -> Vec<String> {
    ["a", "b"]
        .map(|label| process_key(&format!("sync_{mode}_{label}")))
        .to_vec()
}

fn central(mode: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("sync_central_{mode}")))
}

fn sync_app(mode: Mode, label: &'static str) -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &central(label)),
        move |config| {
            config.mode = mode;
        },
    )
    .with_migrations(syncing::migrations())
    .with_services(move |app| {
        app.instance(directory(keys(label)));
        app.instance(
            SyncedResources::new()
                .add::<Accounts>()
                .add::<SharedAccounts>(),
        );
    })
    .create()
}

fn database_app() -> Application {
    sync_app(Mode::Database, "db")
}

fn refusals_app() -> Application {
    sync_app(Mode::Database, "refuse")
}

fn single_app() -> Application {
    sync_app(Mode::SingleDatabase, "single")
}

async fn tenants() -> laravel::container::Inject<Tenants> {
    laravel::resolve::<Tenants>().await.unwrap()
}

fn team(key: &str) -> Team {
    Team(key.to_owned())
}

/// The names of the tenant's copies, in database-per-tenant mode.
async fn members_of(key: &str) -> Vec<String> {
    tenancy::run(&team(key), async {
        Member::for_tenant()?.get().await.map(|rows| {
            let mut names: Vec<String> = rows
                .into_iter()
                .map(|row| format!("{}={}", row.global_id, row.name))
                .collect();
            names.sort();
            names
        })
    })
    .await
    .unwrap()
    .unwrap()
}

/// The names of the tenant's copies, in single-database mode.
async fn shared_members_of(key: &str) -> Vec<String> {
    tenancy::run(&team(key), async {
        SharedMember::for_tenant()?.get().await.map(|rows| {
            let mut names: Vec<String> = rows
                .into_iter()
                .map(|row| format!("{}={}", row.global_id, row.name))
                .collect();
            names.sort();
            names
        })
    })
    .await
    .unwrap()
    .unwrap()
}

async fn rename(global_id: &str, name: &str) {
    execute(&format!(
        "UPDATE accounts SET name = '{name}' WHERE global_id = '{global_id}'"
    ))
    .await;
}

fn is(error: &laravel::Error, expected: fn(&TenancyError) -> bool) -> bool {
    error.downcast_ref::<TenancyError>().is_some_and(expected)
}

async fn create_accounts() {
    execute(
        "CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, global_id TEXT NOT NULL UNIQUE, \
         name TEXT NOT NULL)",
    )
    .await;
    execute("INSERT INTO accounts (global_id, name) VALUES ('u1', 'Ada'), ('u2', 'Brian')").await;
}

#[laravel::test(app = database_app)]
async fn copies_follow_the_central_row_in_each_tenants_database(app: Application) {
    let Some(url) = database_url("copies_follow_the_central_row_in_each_tenants_database") else {
        return;
    };
    with_database(&url, &central("db"), async {
        app.command("migrate").await.assert_successful();
        create_accounts().await;
        with_keys(&url, keys("db"), |teams| async move {
            let (a, b) = (teams[0].0.clone(), teams[1].0.clone());
            for key in [&a, &b] {
                tenancy::run(&team(key), async {
                    execute(
                        "CREATE TABLE members (id BIGSERIAL PRIMARY KEY, global_id TEXT NOT NULL \
                         UNIQUE, name TEXT NOT NULL)",
                    )
                    .await;
                })
                .await
                .unwrap();
            }
            let tenants = tenants().await;

            // Attaching writes the copy into that tenant only.
            syncing::attach::<Accounts>(&tenants, "u1", &a)
                .await
                .unwrap();
            syncing::attach::<Accounts>(&tenants, "u1", &b)
                .await
                .unwrap();
            syncing::attach::<Accounts>(&tenants, "u2", &a)
                .await
                .unwrap();
            // Attaching again is harmless.
            syncing::attach::<Accounts>(&tenants, "u2", &a)
                .await
                .unwrap();
            assert_eq!(members_of(&a).await, ["u1=Ada", "u2=Brian"]);
            assert_eq!(members_of(&b).await, ["u1=Ada"]);
            let attached = syncing::tenants_of::<Accounts>("u1").await.unwrap();
            assert_eq!(
                attached.iter().map(TenantKey::as_str).collect::<Vec<_>>(),
                [a.as_str(), b.as_str()]
            );

            // A push carries a central change to every copy, overwriting a tenant's own edit.
            tenancy::run(&team(&b), async {
                execute("UPDATE members SET name = 'Edited in b' WHERE global_id = 'u1'").await;
            })
            .await
            .unwrap();
            rename("u1", "Ada L.").await;
            let results = syncing::push::<Accounts>(&tenants, "u1").await.unwrap();
            assert_eq!(results.len(), 2);
            assert!(results.iter().all(|(_, result)| result.is_ok()));
            assert_eq!(members_of(&a).await, ["u1=Ada L.", "u2=Brian"]);
            assert_eq!(members_of(&b).await, ["u1=Ada L."]);

            // Detaching deletes one tenant's copy and its record.
            assert!(
                syncing::detach::<Accounts>(&tenants, "u1", &a)
                    .await
                    .unwrap()
            );
            assert!(
                !syncing::detach::<Accounts>(&tenants, "u1", &a)
                    .await
                    .unwrap()
            );
            assert_eq!(members_of(&a).await, ["u2=Brian"]);
            assert_eq!(members_of(&b).await, ["u1=Ada L."]);

            // The central row deleted: a push deletes the remaining copies and their records.
            execute("DELETE FROM accounts WHERE global_id = 'u1'").await;
            let results = syncing::push::<Accounts>(&tenants, "u1").await.unwrap();
            assert!(results.iter().all(|(_, result)| result.is_ok()));
            assert_eq!(members_of(&b).await, Vec::<String>::new());
            assert_eq!(
                syncing::tenants_of::<Accounts>("u1").await.unwrap(),
                Vec::<TenantKey>::new()
            );
            assert_eq!(members_of(&a).await, ["u2=Brian"]);

            // tenants:sync restores a copy deleted in the tenant, and only for --tenant.
            tenancy::run(&team(&a), async {
                execute("DELETE FROM members").await;
            })
            .await
            .unwrap();
            rename("u2", "Brian K.").await;
            app.command(&format!("tenants:sync --resource=accounts --tenant={b}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Synced 0 copies, 0 failed.");
            assert_eq!(members_of(&a).await, Vec::<String>::new());
            app.command("tenants:sync")
                .await
                .assert_successful()
                .assert_error_output_contains("Synced 1 copies, 0 failed.");
            assert_eq!(members_of(&a).await, ["u2=Brian K."]);
        })
        .await;
    })
    .await;
}

#[laravel::test(app = refusals_app)]
async fn syncing_refuses_what_it_cant_do_safely(app: Application) {
    let Some(url) = database_url("syncing_refuses_what_it_cant_do_safely") else {
        return;
    };
    with_database(&url, &central("refuse"), async {
        app.command("migrate").await.assert_successful();
        create_accounts().await;
        with_keys(&url, keys("refuse"), |teams| async move {
            let a = teams[0].0.clone();
            tenancy::run(&team(&a), async {
                execute(
                    "CREATE TABLE members (id BIGSERIAL PRIMARY KEY, global_id TEXT NOT NULL \
                     UNIQUE, name TEXT NOT NULL)",
                )
                .await;
            })
            .await
            .unwrap();
            let tenants = tenants().await;

            // Never from inside a tenant scope: tenant code mustn't write into other tenants.
            let inside = tenancy::run(&team(&a), async {
                (
                    syncing::attach::<Accounts>(&tenants, "u1", &a).await.err(),
                    syncing::push::<Accounts>(&tenants, "u1").await.err(),
                    syncing::detach::<Accounts>(&tenants, "u1", &a).await.err(),
                    syncing::tenants_of::<Accounts>("u1").await.err(),
                    syncing::forget_tenant(&a).await.err(),
                )
            })
            .await
            .unwrap();
            for error in [inside.0, inside.1, inside.2, inside.3, inside.4] {
                let error = error.expect("refused inside a tenant scope");
                assert!(
                    is(&error, |e| matches!(
                        e,
                        TenancyError::SyncInTenantScope { .. }
                    )),
                    "{error}"
                );
            }

            // An unknown tenant, a missing central row, an invalid key or global id: refused,
            // and nothing is recorded.
            let error = syncing::attach::<Accounts>(&tenants, "u1", "nobody")
                .await
                .unwrap_err();
            assert!(
                is(&error, |e| matches!(e, TenancyError::NoSuchTenant { .. })),
                "{error}"
            );
            let error = syncing::attach::<Accounts>(&tenants, "u9", &a)
                .await
                .unwrap_err();
            assert!(
                is(&error, |e| matches!(
                    e,
                    TenancyError::SyncedResourceNotFound { .. }
                )),
                "{error}"
            );
            assert!(
                syncing::attach::<Accounts>(&tenants, "u1", "Not A Key")
                    .await
                    .is_err()
            );
            assert!(syncing::attach::<Accounts>(&tenants, "", &a).await.is_err());
            assert_eq!(
                syncing::tenants_of::<Accounts>("u9").await.unwrap(),
                Vec::<TenantKey>::new()
            );
            assert_eq!(members_of(&a).await, Vec::<String>::new());

            // A record for a tenant the directory no longer knows fails the command, until it's
            // forgotten.
            syncing::attach::<Accounts>(&tenants, "u1", &a)
                .await
                .unwrap();
            execute(
                "INSERT INTO tenant_resources (resource, global_id, tenant_key) \
                 VALUES ('accounts', 'u1', 'gone')",
            )
            .await;
            app.command("tenants:sync")
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("accounts u1 -> gone: no such tenant `gone`")
                .assert_error_output_contains("Synced 1 copies, 1 failed.");
            assert_eq!(syncing::forget_tenant("gone").await.unwrap(), 1);
            app.command("tenants:sync")
                .await
                .assert_successful()
                .assert_error_output_contains("Synced 1 copies, 0 failed.");

            // A resource that isn't registered.
            app.command("tenants:sync --resource=invoices")
                .await
                .assert_exit_code(1)
                .assert_error_output_contains("`invoices` isn't registered");
        })
        .await;
    })
    .await;
}

#[laravel::test(app = single_app)]
async fn copies_follow_the_central_row_in_one_shared_database(app: Application) {
    let Some(url) = database_url("copies_follow_the_central_row_in_one_shared_database") else {
        return;
    };
    with_database(&url, &central("single"), async {
        app.command("migrate").await.assert_successful();
        create_accounts().await;
        execute(
            "CREATE TABLE shared_members (id BIGSERIAL PRIMARY KEY, tenant_id TEXT NOT NULL, \
             global_id TEXT NOT NULL, name TEXT NOT NULL, UNIQUE (tenant_id, global_id))",
        )
        .await;
        let [a, b] = <[String; 2]>::try_from(keys("single")).unwrap();
        let tenants = tenants().await;

        syncing::attach::<SharedAccounts>(&tenants, "u1", &a)
            .await
            .unwrap();
        syncing::attach::<SharedAccounts>(&tenants, "u1", &b)
            .await
            .unwrap();
        syncing::attach::<SharedAccounts>(&tenants, "u2", &b)
            .await
            .unwrap();
        assert_eq!(shared_members_of(&a).await, ["u1=Ada"]);
        assert_eq!(shared_members_of(&b).await, ["u1=Ada", "u2=Brian"]);
        // Each copy carries its own tenant's key.
        assert_eq!(
            support::scalar("SELECT count(*)::text FROM shared_members").await,
            "3"
        );

        rename("u1", "Ada L.").await;
        let results = syncing::push::<SharedAccounts>(&tenants, "u1")
            .await
            .unwrap();
        assert!(results.iter().all(|(_, result)| result.is_ok()));
        assert_eq!(shared_members_of(&a).await, ["u1=Ada L."]);
        assert_eq!(shared_members_of(&b).await, ["u1=Ada L.", "u2=Brian"]);

        assert!(
            syncing::detach::<SharedAccounts>(&tenants, "u1", &b)
                .await
                .unwrap()
        );
        assert_eq!(shared_members_of(&a).await, ["u1=Ada L."]);
        assert_eq!(shared_members_of(&b).await, ["u2=Brian"]);

        execute("DELETE FROM shared_members").await;
        app.command("tenants:sync --resource=shared_accounts")
            .await
            .assert_successful()
            .assert_error_output_contains("Synced 2 copies, 0 failed.");
        assert_eq!(shared_members_of(&a).await, ["u1=Ada L."]);
        assert_eq!(shared_members_of(&b).await, ["u2=Brian"]);

        execute("DELETE FROM accounts").await;
        for id in ["u1", "u2"] {
            let results = syncing::push::<SharedAccounts>(&tenants, id).await.unwrap();
            assert!(results.iter().all(|(_, result)| result.is_ok()));
        }
        assert_eq!(
            support::scalar("SELECT count(*)::text FROM shared_members").await,
            "0"
        );
        assert_eq!(
            support::scalar("SELECT count(*)::text FROM tenant_resources").await,
            "0"
        );
    })
    .await;
}

impl SyncsBack for Accounts {
    type Change = String;

    async fn read_copy(global_id: &str) -> laravel::Result<Option<String>> {
        let copies = Member::for_tenant()?
            .filter(Member::global_id.eq(global_id.to_owned()))
            .get()
            .await?;
        Ok(copies.into_iter().next().map(|member| member.name))
    }

    async fn save_central(
        global_id: &str,
        name: &String,
        _from: &TenantKey,
    ) -> laravel::Result<()> {
        assert_eq!(tenancy::current_key(), None);
        if name.is_empty() {
            return Err(laravel::Error::msg("an account needs a name"));
        }
        rename(global_id, name).await;
        Ok(())
    }
}

fn back_app() -> Application {
    sync_app(Mode::Database, "back")
}

/// `pull`: one tenant's change reaches the central row and every other tenant's copy.
#[laravel::test(app = back_app)]
async fn a_tenants_change_reaches_the_central_row_and_the_other_tenants(app: Application) {
    let Some(url) = database_url("a_tenants_change_reaches_the_central_row") else {
        return;
    };
    let keys = keys("back");
    with_database(&url, &central("back"), async {
        app.command("migrate").await.assert_successful();
        create_accounts().await;
        with_keys(&url, keys.clone(), |teams| async move {
            for team in &teams {
                tenancy::run(team, async {
                    execute(
                        "CREATE TABLE members (id BIGSERIAL PRIMARY KEY, global_id TEXT NOT NULL, \
                         name TEXT NOT NULL)",
                    )
                    .await;
                })
                .await
                .unwrap();
            }
            let (a, b) = (teams[0].0.clone(), teams[1].0.clone());
            let tenants = tenants().await;
            let in_a = async |name: &'static str| {
                tenancy::run(&team(&a), async move {
                    let mut members = Member::for_tenant().unwrap().get().await.unwrap();
                    members[0].update().name(name.to_owned()).await.unwrap();
                })
                .await
                .unwrap();
            };
            for key in [&a, &b] {
                syncing::attach::<Accounts>(&tenants, "u1", key)
                    .await
                    .unwrap();
            }

            in_a("Ada of A").await;
            let results = syncing::pull::<Accounts>(&tenants, "u1", &a).await.unwrap();
            assert_eq!(
                results.iter().filter(|(_, result)| result.is_ok()).count(),
                2
            );
            assert_eq!(find_account("u1").await.unwrap().unwrap().name, "Ada of A");
            assert_eq!(members_of(&b).await, ["u1=Ada of A"]);

            // Refused: nothing moves. Neither does a pull from inside a tenant, of a copy the tenant
            // isn't recorded as holding, or of a central row that's gone.
            in_a("").await;
            assert!(syncing::pull::<Accounts>(&tenants, "u1", &a).await.is_err());
            assert_eq!(members_of(&b).await, ["u1=Ada of A"]);
            let refused = tenancy::run(&team(&b), async {
                syncing::pull::<Accounts>(&tenants, "u1", &b).await
            })
            .await
            .unwrap();
            assert!(is(&refused.unwrap_err(), |error| matches!(
                error,
                TenancyError::SyncInTenantScope { .. }
            )));
            let missing =
                |error: &TenancyError| matches!(error, TenancyError::SyncedResourceNotFound { .. });
            assert!(is(
                &syncing::pull::<Accounts>(&tenants, "u2", &a)
                    .await
                    .unwrap_err(),
                missing
            ));
            execute("DELETE FROM accounts").await;
            assert!(is(
                &syncing::pull::<Accounts>(&tenants, "u1", &b)
                    .await
                    .unwrap_err(),
                missing
            ));
            assert!(find_account("u1").await.unwrap().is_none());
        })
        .await;
    })
    .await;
}
