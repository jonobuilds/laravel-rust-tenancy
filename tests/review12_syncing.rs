//! Review 12: resource syncing when pushes, attaches and detaches of one copy overlap, and when a
//! tenant goes and its key is used again. On the driver `TENANCY_TEST_DRIVER` selects.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::model::model;
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::deletion::{self, TenantDeletions};
use laravel_rust_tenancy::models::TenantModel as _;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::syncing::{self, SyncedResource, SyncedResources};
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy, tenant_model};
use support::{
    PREFIX, Team, TestDriver, database_builder_on, database_url, driver, execute, process_key,
    scalar, url_or_unreachable, with_database, with_database_name, with_keys,
};
use tokio::sync::Semaphore;

#[model(table = "accounts")]
pub struct Account {
    pub id: i64,
    pub global_id: String,
    pub name: String,
}

#[model(table = "members")]
pub struct Member {
    pub id: i64,
    pub global_id: String,
    pub name: String,
}

tenant_model!(Member);

/// Stops the first copy written while it's armed, once the central row has been read.
struct Gate {
    armed: AtomicBool,
    entered: Semaphore,
    opened: Semaphore,
}

impl Gate {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: Semaphore::const_new(0),
            opened: Semaphore::const_new(0),
        }
    }

    async fn pass(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.add_permits(1);
            self.opened.acquire().await.unwrap().forget();
        }
    }

    /// Run `first` until it's about to write its copy, then `change`, then `second` beside it for
    /// a moment, and let both end.
    async fn overlap<A, B>(
        &self,
        first: impl Future<Output = A>,
        change: impl Future<Output = ()>,
        second: impl Future<Output = B>,
    ) -> (A, B) {
        self.armed.store(true, Ordering::SeqCst);
        tokio::join!(first, async {
            self.entered.acquire().await.unwrap().forget();
            change.await;
            let mut second = std::pin::pin!(second);
            let done = tokio::time::timeout(Duration::from_millis(500), &mut second).await;
            self.opened.add_permits(1);
            match done {
                Ok(done) => done,
                Err(_) => second.await,
            }
        })
    }
}

static GATES: [Gate; 3] = [Gate::new(), Gate::new(), Gate::new()];

struct Accounts<const TEST: usize>;

const LOSES_THE_LOCK: usize = 8;

impl<const TEST: usize> SyncedResource for Accounts<TEST> {
    const NAME: &'static str = "accounts";
    type Row = Account;

    async fn find(global_id: &str) -> laravel::Result<Option<Account>> {
        if global_id == "broken" {
            return Err(laravel::Error::msg("this account can't be read"));
        }
        if TEST == LOSES_THE_LOCK {
            // What a restarted server or a proxy does to the session that holds the lock.
            execute(
                "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' \
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .await;
        }
        Account::query()
            .filter(Account::global_id.eq(global_id.to_owned()))
            .first()
            .await
    }

    async fn save_copy(account: &Account) -> laravel::Result<()> {
        if let Some(gate) = GATES.get(TEST) {
            gate.pass().await;
        }
        let existing = Member::for_tenant()?
            .filter(Member::global_id.eq(account.global_id.clone()))
            .first()
            .await?;
        match existing {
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

/// Another resource that took the same name.
struct Impostor;

impl SyncedResource for Impostor {
    const NAME: &'static str = "accounts";
    type Row = ();

    async fn find(_: &str) -> laravel::Result<Option<()>> {
        Ok(None)
    }

    async fn save_copy((): &()) -> laravel::Result<()> {
        Ok(())
    }

    async fn delete_copy(global_id: &str) -> laravel::Result<()> {
        Accounts::<9>::delete_copy(global_id).await
    }
}

fn central(label: &str) -> String {
    format!("{PREFIX}{}", process_key(&format!("r12_central_{label}")))
}

fn key(label: &str) -> String {
    process_key(&format!("r12_{label}"))
}

fn app_with(label: &'static str, resources: SyncedResources) -> Application {
    let url = url_or_unreachable();
    let central = with_database_name(&url, &central(label));
    database_builder_on(&url, &central, |config| config.mode = Mode::Database)
        .with_migrations(syncing::migrations())
        .with_migrations(deletion::migrations())
        .with_services(move |app| {
            app.instance(Tenants::new(find_with(|key: TenantKey| async move {
                Ok(Some(Team(key.into())))
            })));
            app.instance(resources);
            app.instance(TenantDeletions::new(|_: TenantKey| async { Ok(()) }));
        })
        .create()
}

fn pushes_app() -> Application {
    app_with("pushes", SyncedResources::new())
}

fn detach_app() -> Application {
    app_with("detach", SyncedResources::new())
}

fn attach_app() -> Application {
    app_with("attach", SyncedResources::new())
}

fn reused_app() -> Application {
    app_with("reused", SyncedResources::new().add::<Accounts<9>>())
}

fn names_app() -> Application {
    app_with(
        "names",
        SyncedResources::new()
            .add::<Accounts<9>>()
            .add::<Impostor>(),
    )
}

fn broken_app() -> Application {
    app_with("broken", SyncedResources::new().add::<Accounts<9>>())
}

fn lost_app() -> Application {
    app_with("lost", SyncedResources::new())
}

/// A central database with the account `u1`, and one tenant with an empty `members` table.
async fn with_tenant(
    app: &Application,
    label: &'static str,
    body: impl AsyncFnOnce(Team, laravel::container::Inject<Tenants>),
) {
    let Some(url) = database_url(label) else {
        return;
    };
    with_database(&url, &central(label), async {
        app.command("migrate").await.assert_successful();
        execute(
            "CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, global_id TEXT NOT NULL, \
             name TEXT NOT NULL)",
        )
        .await;
        execute("INSERT INTO accounts (global_id, name) VALUES ('u1', 'old')").await;
        with_keys(&url, vec![key(label)], |teams| async move {
            let team = teams.into_iter().next().unwrap();
            members_table(&team).await;
            body(team, laravel::resolve::<Tenants>().await.unwrap()).await;
        })
        .await;
    })
    .await;
}

async fn members_table(team: &Team) {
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

async fn copies(team: &Team) -> Vec<String> {
    tenancy::run(team, async {
        let members = Member::for_tenant().unwrap().get().await.unwrap();
        members.into_iter().map(|member| member.name).collect()
    })
    .await
    .unwrap()
}

async fn rename() {
    execute("UPDATE accounts SET name = 'new' WHERE global_id = 'u1'").await;
}

fn all_ok(results: laravel::Result<laravel_rust_tenancy::TenantResults>) {
    for (key, result) in results.unwrap() {
        result.unwrap_or_else(|error| panic!("{key}: {error}"));
    }
}

/// R12-1: a push that read the row before it changed must not have the last word.
#[laravel::test(app = pushes_app)]
async fn an_older_push_doesnt_overwrite_a_newer_one(app: Application) {
    type R = Accounts<0>;
    with_tenant(&app, "pushes", async |team, tenants| {
        syncing::attach::<R>(&tenants, "u1", &team.0).await.unwrap();
        let (older, newer) = GATES[0]
            .overlap(
                syncing::push::<R>(&tenants, "u1"),
                rename(),
                syncing::push::<R>(&tenants, "u1"),
            )
            .await;
        all_ok(older);
        all_ok(newer);
        assert_eq!(copies(&team).await, ["new"]);
    })
    .await;
}

/// R12-2: a tenant that was detached keeps nothing, also when a push was under way.
#[laravel::test(app = detach_app)]
async fn a_push_doesnt_bring_back_a_detached_copy(app: Application) {
    type R = Accounts<1>;
    with_tenant(&app, "detach", async |team, tenants| {
        syncing::attach::<R>(&tenants, "u1", &team.0).await.unwrap();
        let (pushed, detached) = GATES[1]
            .overlap(
                syncing::push::<R>(&tenants, "u1"),
                async {},
                syncing::detach::<R>(&tenants, "u1", &team.0),
            )
            .await;
        all_ok(pushed);
        assert!(detached.unwrap());
        assert_eq!(copies(&team).await, Vec::<String>::new());
        assert_eq!(
            syncing::tenants_of::<R>("u1").await.unwrap(),
            Vec::<TenantKey>::new()
        );
    })
    .await;
}

/// R12-3: an attach that read the row before it changed, beside the push of the change.
#[laravel::test(app = attach_app)]
async fn an_attach_beside_a_push_leaves_the_newest_row(app: Application) {
    type R = Accounts<2>;
    with_tenant(&app, "attach", async |team, tenants| {
        let (attached, pushed) = GATES[2]
            .overlap(
                syncing::attach::<R>(&tenants, "u1", &team.0),
                rename(),
                syncing::push::<R>(&tenants, "u1"),
            )
            .await;
        attached.unwrap();
        all_ok(pushed);
        assert_eq!(copies(&team).await, ["new"]);
    })
    .await;
}

/// R12-4: the next tenant with a removed tenant's key must not get its rows.
#[laravel::test(app = reused_app)]
async fn a_new_tenant_with_a_used_key_gets_no_copies(app: Application) {
    type R = Accounts<9>;
    with_tenant(&app, "reused", async |team, tenants| {
        syncing::attach::<R>(&tenants, "u1", &team.0).await.unwrap();
        tenants.deprovision(&team).await.unwrap();
        assert_eq!(scalar("SELECT count(*) FROM tenant_resources").await, "0");

        tenants.provision(&team).await.unwrap();
        members_table(&team).await;
        all_ok(syncing::push::<R>(&tenants, "u1").await);
        app.command("tenants:sync").await.assert_successful();
        assert_eq!(copies(&team).await, Vec::<String>::new());

        // Another tenant's records stay.
        syncing::attach::<R>(&tenants, "u1", &team.0).await.unwrap();
        execute(
            "INSERT INTO tenant_resources (resource, global_id, tenant_key) \
             VALUES ('accounts', 'u1', 'other')",
        )
        .await;
        app.command(&format!("tenants:delete --tenant={} --force", team.0))
            .await
            .assert_successful();
        assert_eq!(
            scalar("SELECT max(tenant_key) FROM tenant_resources").await,
            "other"
        );
        assert_eq!(scalar("SELECT count(*) FROM tenant_resources").await, "1");
    })
    .await;
}

/// R12-5: of two resources with one name, `tenants:sync` would write one's copies as the other's.
#[laravel::test(app = names_app)]
async fn two_resources_with_one_name_are_refused(app: Application) {
    with_tenant(&app, "names", async |team, tenants| {
        syncing::attach::<Accounts<9>>(&tenants, "u1", &team.0)
            .await
            .unwrap();
        app.command("tenants:sync")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("more than one synced resource is named `accounts`");
        assert_eq!(copies(&team).await, ["old"]);
    })
    .await;
}

/// R12-6: a row that can't be read fails alone.
#[laravel::test(app = broken_app)]
async fn a_row_that_cant_be_read_doesnt_stop_the_others(app: Application) {
    with_tenant(&app, "broken", async |team, tenants| {
        syncing::attach::<Accounts<9>>(&tenants, "u1", &team.0)
            .await
            .unwrap();
        execute(&format!(
            "INSERT INTO tenant_resources (resource, global_id, tenant_key) \
             VALUES ('accounts', 'broken', '{}')",
            team.0
        ))
        .await;
        rename().await;
        app.command("tenants:sync")
            .await
            .assert_exit_code(1)
            .assert_error_output_contains("this account can't be read")
            .assert_error_output_contains("Synced 1 copies, 1 failed.");
        assert_eq!(copies(&team).await, ["new"]);
    })
    .await;
}

/// Without its lock a push can't know that it's the last, so it writes nothing and says so.
/// PostgreSQL only: the suite's MySQL user can't look up who holds a lock.
#[laravel::test(app = lost_app)]
async fn a_push_that_lost_its_lock_writes_nothing(app: Application) {
    if driver() != TestDriver::Postgres {
        return;
    }
    with_tenant(&app, "lost", async |team, tenants| {
        syncing::attach::<Accounts<9>>(&tenants, "u1", &team.0)
            .await
            .unwrap();
        rename().await;
        let results = syncing::push::<Accounts<LOSES_THE_LOCK>>(&tenants, "u1")
            .await
            .unwrap();
        let (_, result) = results.into_iter().next().unwrap();
        let error = result.unwrap_err().to_string();
        assert!(error.contains("was lost"), "{error}");
        assert_eq!(copies(&team).await, ["old"]);
        all_ok(syncing::push::<Accounts<9>>(&tenants, "u1").await);
        assert_eq!(copies(&team).await, ["new"]);
    })
    .await;
}
