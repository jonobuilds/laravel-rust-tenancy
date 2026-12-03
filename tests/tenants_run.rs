//! `tenants:run`: the application's registered commands, run in each selected tenant's scope, on
//! the driver `TENANCY_TEST_DRIVER` selects. Tests that need a database server skip without
//! `TENANCY_TEST_DATABASE_URL`; the rest run on an unreachable URL.

// Tests stay async so `#[laravel::test]` runs them inside the application's context.
#![allow(
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::large_futures,
    missing_docs
)]

mod support;

use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::sync::Arc;

use laravel::Application;
use laravel::console::{Console, clap, command};
use laravel::testing::MakesConsoleRequests;
use laravel_rust_tenancy::resolvers::find_with;
use laravel_rust_tenancy::tenant_commands::TenantCommands;
use laravel_rust_tenancy::{Mode, TenantKey, Tenants, tenancy};
use support::{
    PREFIX, Team, database_builder, database_builder_on, database_url, process_key,
    unreachable_url, url_or_unreachable, with_database_name, with_keys,
};

/// Print the current tenant and, with `--database`, the database the default connection is on.
#[derive(clap::Parser)]
#[command(name = "probe:where")]
struct Where {
    /// Also print the current database.
    #[arg(long)]
    database: bool,
    /// Print this word too, to check arguments reach the command.
    #[arg(long)]
    say: Option<String>,
}

#[command]
impl Where {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let key = tenancy::require_key()?;
        let mut line = format!("probe in {key}");
        if self.database {
            let _ = write!(line, " on {}", support::current_database().await);
        }
        if let Some(word) = self.say {
            let _ = write!(line, " says {word}");
        }
        console.line(line);
        Ok(0)
    }
}

/// Fails, by error, for tenants whose key starts with `broken`, and exits 3 for `exit3`.
#[derive(clap::Parser)]
#[command(name = "probe:fails")]
struct Fails;

#[command]
impl Fails {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        let key = tenancy::require_key()?;
        if key.starts_with("broken") {
            return Err(laravel::Error::msg("fails on purpose"));
        }
        if key.starts_with("exit3") {
            return Ok(3);
        }
        console.line(format!("fine in {key}"));
        Ok(0)
    }
}

/// A command registered with the application only, not with `TenantCommands`.
#[derive(clap::Parser)]
#[command(name = "probe:central")]
struct CentralOnly;

#[command]
impl CentralOnly {
    async fn handle(self) -> laravel::Result<u8> {
        Ok(0)
    }
}

/// A directory of exactly `keys`, enumerated in key order.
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

fn registry() -> TenantCommands {
    TenantCommands::new().add::<Where>().add::<Fails>()
}

fn run_app(url: &str, keys: Vec<String>, register: bool) -> Application {
    database_builder(url, |_| {})
        .with_services(move |app| {
            app.instance(directory(keys));
            if register {
                app.instance(registry());
            }
        })
        .with_commands(|commands, _| {
            commands.add::<CentralOnly>();
        })
        .create()
}

// Without a server: the tenant scope is entered without connecting.

fn offline_keys() -> Vec<String> {
    ["alpha", "broken_b", "exit3_c", "gamma"]
        .map(str::to_owned)
        .to_vec()
}

fn offline_app() -> Application {
    run_app(&unreachable_url(), offline_keys(), true)
}

#[laravel::test(app = offline_app)]
async fn runs_a_registered_command_in_every_tenants_scope_in_order(app: Application) {
    let result = app.command("tenants:run probe:where").await;
    result.assert_successful();
    let output = result.output();
    let order: Vec<usize> = offline_keys()
        .iter()
        .map(|key| {
            output
                .find(&format!("probe in {key}\n"))
                .unwrap_or_else(|| panic!("no line for {key} in {output}"))
        })
        .collect();
    assert!(order.is_sorted(), "{output}");
    result.assert_error_output_contains("Ran `probe:where` for 4 tenants, 0 failed.");
}

#[laravel::test(app = offline_app)]
async fn passes_the_commands_own_arguments_after_the_separator(app: Application) {
    app.command("tenants:run probe:where --tenant=alpha -- --say=hello")
        .await
        .assert_successful()
        .assert_output_contains("probe in alpha says hello");
}

#[laravel::test(app = offline_app)]
async fn runs_only_the_selected_tenants_in_the_order_given(app: Application) {
    let result = app
        .command("tenants:run probe:where --tenant=gamma --tenant=alpha")
        .await;
    result
        .assert_successful()
        .assert_output_missing("probe in broken_b")
        .assert_output_missing("probe in exit3_c");
    let output = result.output();
    assert!(
        output.find("probe in gamma").unwrap() < output.find("probe in alpha").unwrap(),
        "{output}"
    );
}

#[laravel::test(app = offline_app)]
async fn continues_past_failures_and_exits_non_zero(app: Application) {
    app.command("tenants:run probe:fails")
        .await
        .assert_exit_code(1)
        .assert_output_contains("fine in alpha")
        .assert_output_contains("fine in gamma")
        .assert_error_output_contains("broken_b: failed: fails on purpose")
        .assert_error_output_contains("exit3_c: exited with status 3")
        .assert_error_output_contains("for 2 tenants, 2 failed. Failed: broken_b, exit3_c");
}

#[laravel::test(app = offline_app)]
async fn stop_on_failure_stops_at_the_first_failing_tenant(app: Application) {
    app.command("tenants:run probe:fails --stop-on-failure")
        .await
        .assert_exit_code(1)
        .assert_output_contains("fine in alpha")
        .assert_output_missing("fine in gamma")
        .assert_error_output_missing("exit3_c");
}

#[laravel::test(app = offline_app)]
async fn an_unknown_tenant_fails_and_the_others_still_run(app: Application) {
    app.command("tenants:run probe:where --tenant=nobody --tenant=alpha")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("nobody: no such tenant")
        .assert_output_contains("probe in alpha");
}

#[laravel::test(app = offline_app)]
async fn an_invalid_key_runs_nothing(app: Application) {
    app.command("tenants:run probe:where --tenant=alpha --tenant=Not-Valid")
        .await
        .assert_failed()
        .assert_output_missing("probe in");
}

#[laravel::test(app = offline_app)]
async fn refuses_a_command_that_isnt_registered_for_tenants(app: Application) {
    // `probe:central` is an application command, but not a tenant command.
    app.command("tenants:run probe:central")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("`probe:central` isn't registered with `TenantCommands`")
        .assert_error_output_contains("Registered: probe:fails, probe:where");
}

#[laravel::test(app = offline_app)]
async fn refuses_the_packages_own_commands(app: Application) {
    app.command("tenants:run tenants:migrate")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("choose their tenants themselves");
}

#[laravel::test(app = offline_app)]
async fn bad_arguments_fail_before_any_tenant_runs(app: Application) {
    app.command("tenants:run probe:where -- --no-such-option")
        .await
        .assert_exit_code(2)
        .assert_output_missing("probe in");
}

#[laravel::test(app = offline_app)]
async fn a_tenant_command_isnt_an_application_command(app: Application) {
    // Registered only with `TenantCommands`, so it can't run without a tenant.
    app.command("probe:where").await.assert_failed();
}

fn unregistered_app() -> Application {
    run_app(&unreachable_url(), offline_keys(), false)
}

#[laravel::test(app = unregistered_app)]
async fn without_a_registry_nothing_runs(app: Application) {
    app.command("tenants:run probe:where")
        .await
        .assert_exit_code(1)
        .assert_error_output_contains("No tenant commands are registered");
}

// Against a server: the command's queries go to the tenant's database.

fn server_keys() -> Vec<String> {
    ["run_a", "run_b", "run_unready", "run_ready"]
        .map(process_key)
        .to_vec()
}

fn server_app() -> Application {
    run_app(&url_or_unreachable(), server_keys(), true)
}

#[laravel::test(app = server_app)]
async fn database_per_tenant_runs_on_each_tenants_database(app: Application) {
    let Some(url) = database_url("database_per_tenant_runs_on_each_tenants_database") else {
        return;
    };
    let keys = server_keys();
    with_keys(&url, keys[..2].to_vec(), |teams| async move {
        let result = app
            .command(&format!(
                "tenants:run probe:where --tenant={} --tenant={} -- --database",
                teams[0].0, teams[1].0
            ))
            .await;
        result.assert_successful();
        for team in &teams {
            let database = support::database_name(
                laravel::config().section::<laravel_rust_tenancy::TenancyConfig>(),
                &team.0,
            );
            let stem = database
                .rsplit('/')
                .next()
                .unwrap()
                .trim_end_matches(".sqlite");
            result.assert_output_contains(&format!("probe in {} on {stem}", team.0));
        }
    })
    .await;
}

#[laravel::test(app = server_app)]
async fn a_tenant_that_isnt_ready_is_reported_and_its_command_doesnt_run(app: Application) {
    let Some(url) = database_url("a_tenant_that_isnt_ready_is_reported_and_its_command_doesnt_run")
    else {
        return;
    };
    let keys = server_keys();
    // Only `run_ready` gets a ready database; `run_unready` has none.
    with_keys(&url, keys[3..].to_vec(), |teams| async move {
        app.command(&format!(
            "tenants:run probe:where --tenant={} --tenant={}",
            keys[2], teams[0].0
        ))
        .await
        .assert_exit_code(1)
        .assert_error_output_contains(&format!("{}: failed", keys[2]))
        .assert_output_missing(&format!("probe in {}", keys[2]))
        .assert_output_contains(&format!("probe in {}", teams[0].0));
    })
    .await;
}

// Single-database mode: the scope is the tenant key on the central connection.

fn single_keys() -> Vec<String> {
    ["single_a", "single_b"].map(process_key).to_vec()
}

fn single_app() -> Application {
    let url = url_or_unreachable();
    database_builder_on(
        &url,
        &with_database_name(&url, &format!("{PREFIX}{}", process_key("run_single"))),
        |config| config.mode = Mode::SingleDatabase,
    )
    .with_services(|app| {
        app.instance(directory(single_keys()));
        app.instance(registry());
    })
    .create()
}

#[laravel::test(app = single_app)]
async fn single_database_mode_runs_each_tenants_scope(app: Application) {
    let result = app.command("tenants:run probe:where").await;
    result.assert_successful();
    for key in single_keys() {
        result.assert_output_contains(&format!("probe in {key}\n"));
    }
}
